// SPDX-License-Identifier: MIT
//! Searching file contents (`git grep`; ADR 0005, step 6, #728).
//!
//! The work is done by the code the command line uses:
//! `rgit_porcelain::grep` compiles the patterns and their expression,
//! selects the lines of a file, adds the context around them and walks
//! the index and trees. This module only feeds it files and hands out
//! the result one file at a time.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bstr::{BStr, BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_index::Index;
use rgit_pathspec::{DirInterest, ParseOptions, Pathspec};
use rgit_porcelain::grep::pattern::{Atom, Matcher, Syntax, Token};
use rgit_porcelain::grep::source::{
    self, IndexItem, IndexWalk, TreeWalk, read_worktree_file, walk_dir, within_depth,
};
use rgit_porcelain::grep::{self as core, Context, FuncName, LineKind};
use rgit_porcelain::messages::grep as msg;
use rgit_worktree::ignore::Excludes;
use rgit_worktree::precompose::Precompose;

use crate::{
    AttributeChecker, AttributeSource, Cancel, Error, OpenOptions, PatternSyntax, Repository,
    Result,
};

/// What [`Repository::grep`] searches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum GrepSource {
    /// The tracked files of the work tree as they are on disk (`git
    /// grep`). Files marked assume-unchanged or skip-worktree are read
    /// from the index; symbolic links and submodules are skipped.
    #[default]
    WorkTree,
    /// The blobs of the index (`git grep --cached`).
    Index,
    /// The files of a tree, given as a revision (`git grep <rev>`): a
    /// commit, a tag or a tree. Paths are those in the tree, without the
    /// `<rev>:` prefix git prints.
    Tree(BString),
    /// The regular files below a directory, tracked or not, without a
    /// repository's index (`git grep --no-index`, run in that directory).
    /// Paths are relative to it; attributes do not apply and `.gitignore`
    /// files only with [`GrepOptions::exclude_standard`].
    Directory(PathBuf),
}

/// Why a [`Repository::grep`] ended before every file was searched
/// ([`GrepMatches::stopped`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GrepStop {
    /// [`GrepOptions::max_files`] files with matches were handed out.
    MaxFiles,
    /// [`GrepOptions::max_matches`] matching lines were found.
    MaxMatches,
    /// [`GrepOptions::max_bytes`] bytes of files were searched.
    MaxBytes,
    /// [`GrepOptions::time_budget`] was used up.
    TimeBudget,
}

/// What to search for and where, for [`Repository::grep`].
///
/// Patterns are combined as on git's command line: adjacent patterns are
/// alternatives (a line matches if any of them does), [`and`] binds
/// tighter than that, [`negate`] (`--not`) tighter than [`and`], and [`group_start`] /
/// [`group_end`] are git's `(` and `)`.
///
/// ```
/// use rgit::{GrepOptions, GrepSource, PatternSyntax};
///
/// // git grep -n -E -e 'fn [a-z]+' --and --not -e test --cached -- src
/// let opts = GrepOptions::new()
///     .syntax(PatternSyntax::Extended)
///     .pattern("fn [a-z]+")
///     .and()
///     .negate()
///     .pattern("test")
///     .source(GrepSource::Index)
///     .path("src");
/// # let _ = opts;
/// ```
///
/// [`and`]: GrepOptions::and
/// [`negate`]: GrepOptions::negate
/// [`group_start`]: GrepOptions::group_start
/// [`group_end`]: GrepOptions::group_end
#[derive(Debug, Clone, Default)]
pub struct GrepOptions {
    tokens: Vec<Token>,
    syntax: Option<PatternSyntax>,
    ignore_case: bool,
    word: bool,
    invert: bool,
    all_match: bool,
    source: GrepSource,
    paths: Vec<BString>,
    max_count: Option<usize>,
    files_with_matches: bool,
    before: usize,
    after: usize,
    text: bool,
    cancel: Option<Cancel>,
    untracked: bool,
    exclude_standard: Option<bool>,
    recurse_submodules: Option<bool>,
    textconv: bool,
    show_function: bool,
    function_context: bool,
    max_depth: Option<usize>,
    max_files: Option<usize>,
    max_matches: Option<usize>,
    max_bytes: Option<u64>,
    time_budget: Option<Duration>,
    resume_after: Option<BString>,
}

impl GrepOptions {
    /// No patterns yet; search the work tree.
    #[must_use]
    pub fn new() -> GrepOptions {
        GrepOptions::default()
    }

    /// Add a pattern (`-e <pattern>`). A pattern with newlines is a list
    /// of alternatives, as in git.
    #[must_use]
    pub fn pattern(mut self, pattern: impl Into<String>) -> GrepOptions {
        self.tokens.push(Token::Pattern(pattern.into()));
        self
    }

    /// `--and`: the expressions before and after must both match.
    #[must_use]
    pub fn and(mut self) -> GrepOptions {
        self.tokens.push(Token::And);
        self
    }

    /// `--or`: the default between patterns; accepted for clarity.
    #[must_use]
    pub fn or(mut self) -> GrepOptions {
        self.tokens.push(Token::Or);
        self
    }

    /// `--not`: the expression after must not match.
    #[must_use]
    pub fn negate(mut self) -> GrepOptions {
        self.tokens.push(Token::Not);
        self
    }

    /// `(`: start a group.
    #[must_use]
    pub fn group_start(mut self) -> GrepOptions {
        self.tokens.push(Token::Open);
        self
    }

    /// `)`: end a group.
    #[must_use]
    pub fn group_end(mut self) -> GrepOptions {
        self.tokens.push(Token::Close);
        self
    }

    /// `--all-match`: with alternatives at the top level, a file matches
    /// only if every alternative matches some line of it.
    #[must_use]
    pub fn all_match(mut self, yes: bool) -> GrepOptions {
        self.all_match = yes;
        self
    }

    /// How the patterns are written (`-G`, `-E`, `-F`, `-P`). Without
    /// it `grep.patternType` decides (or `grep.extendedRegexp`), else
    /// basic regular expressions.
    #[must_use]
    pub fn syntax(mut self, syntax: PatternSyntax) -> GrepOptions {
        self.syntax = Some(syntax);
        self
    }

    /// `-i`: ignore case.
    #[must_use]
    pub fn ignore_case(mut self, yes: bool) -> GrepOptions {
        self.ignore_case = yes;
        self
    }

    /// `-w`: match whole words only.
    #[must_use]
    pub fn word(mut self, yes: bool) -> GrepOptions {
        self.word = yes;
        self
    }

    /// `-v`: select the lines that do not match.
    #[must_use]
    pub fn invert(mut self, yes: bool) -> GrepOptions {
        self.invert = yes;
        self
    }

    /// What to search ([`GrepSource::WorkTree`] by default).
    #[must_use]
    pub fn source(mut self, source: GrepSource) -> GrepOptions {
        self.source = source;
        self
    }

    /// Search only below `path`: a pathspec relative to the top of the
    /// work tree, with git's magic (`:(glob)`, `:!exclude`, ...); several
    /// calls add alternatives. Without any, everything is searched.
    #[must_use]
    pub fn path(mut self, path: impl AsRef<[u8]>) -> GrepOptions {
        self.paths.push(path.as_ref().into());
        self
    }

    /// `-m <n>`: select at most `n` lines per file.
    #[must_use]
    pub fn max_count(mut self, n: usize) -> GrepOptions {
        self.max_count = Some(n);
        self
    }

    /// `-l`: hand out the matching files without their lines; the search
    /// of a file stops at its first match.
    #[must_use]
    pub fn files_with_matches(mut self, yes: bool) -> GrepOptions {
        self.files_with_matches = yes;
        self
    }

    /// `-C <n>`: `n` lines of context before and after each selected line.
    #[must_use]
    pub fn context(self, n: usize) -> GrepOptions {
        self.before_context(n).after_context(n)
    }

    /// `-B <n>`: `n` lines of context before each selected line.
    #[must_use]
    pub fn before_context(mut self, n: usize) -> GrepOptions {
        self.before = n;
        self
    }

    /// `-A <n>`: `n` lines of context after each selected line.
    #[must_use]
    pub fn after_context(mut self, n: usize) -> GrepOptions {
        self.after = n;
        self
    }

    /// `-a`: hand out the lines of binary files too.
    #[must_use]
    pub fn text(mut self, yes: bool) -> GrepOptions {
        self.text = yes;
        self
    }

    /// Stop the search from another thread: the iterator then returns
    /// [`Error::Cancelled`] before the next file.
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> GrepOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Stop after `n` files with matches were handed out. The iterator
    /// then ends and [`GrepMatches::stopped`] says
    /// [`GrepStop::MaxFiles`]; continue with
    /// [`resume_after`](GrepOptions::resume_after).
    #[must_use]
    pub fn max_files(mut self, n: usize) -> GrepOptions {
        self.max_files = Some(n);
        self
    }

    /// Stop once `n` matching lines were found in the files handed out
    /// (the file that reaches `n` is handed out whole; this counts the
    /// lines [`GrepFile::match_count`] counts, so
    /// [`max_count`](GrepOptions::max_count) applies first).
    /// [`GrepMatches::stopped`] then says [`GrepStop::MaxMatches`].
    #[must_use]
    pub fn max_matches(mut self, n: usize) -> GrepOptions {
        self.max_matches = Some(n);
        self
    }

    /// Stop once files of `n` bytes in all were read and searched (the
    /// file that crosses `n` is searched whole, as are the files with no
    /// match). [`GrepMatches::stopped`] then says [`GrepStop::MaxBytes`].
    #[must_use]
    pub fn max_bytes(mut self, n: u64) -> GrepOptions {
        self.max_bytes = Some(n);
        self
    }

    /// Stop between two files once `budget` has passed since
    /// [`Repository::grep`] was called ([`GrepStop::TimeBudget`]). A file
    /// that is being searched is searched to its end.
    #[must_use]
    pub fn time_budget(mut self, budget: Duration) -> GrepOptions {
        self.time_budget = Some(budget);
        self
    }

    /// Continue a search that stopped early: skip every file whose path
    /// (below the searched top, as [`GrepFile::path`] shows it) sorts at
    /// or before `cursor`, in byte order. Pass the [`GrepMatches::cursor`]
    /// of the search that stopped, with the same options otherwise. Files
    /// come in path order, so the continuation has exactly the files the
    /// stopped search did not reach.
    #[must_use]
    pub fn resume_after(mut self, cursor: impl AsRef<[u8]>) -> GrepOptions {
        self.resume_after = Some(cursor.as_ref().into());
        self
    }

    /// `--untracked`: with [`GrepSource::WorkTree`], search the untracked
    /// files too (after the tracked ones). Ignored files are left out
    /// unless [`exclude_standard`](GrepOptions::exclude_standard) is
    /// `false`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let opts = rgit::GrepOptions::new().pattern("TODO").untracked(true);
    /// for file in repo.grep(opts)? {
    ///     println!("{}", file?.path());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn untracked(mut self, yes: bool) -> GrepOptions {
        self.untracked = yes;
        self
    }

    /// `--[no-]exclude-standard`: whether the ignore rules (`.gitignore`,
    /// `info/exclude`, `core.excludesFile`) hide files from
    /// [`untracked`](GrepOptions::untracked) (default: yes) and
    /// [`GrepSource::Directory`] searches (default: no).
    #[must_use]
    pub fn exclude_standard(mut self, yes: bool) -> GrepOptions {
        self.exclude_standard = Some(yes);
        self
    }

    /// `--[no-]recurse-submodules`: also search the checked-out
    /// submodules (with [`GrepSource::Index`] their index, with
    /// [`GrepSource::Tree`] the commits the tree records, read from the
    /// submodule's repository). Their paths are below the submodule's;
    /// pathspecs apply to the full paths. Default: `submodule.recurse`.
    #[must_use]
    pub fn recurse_submodules(mut self, yes: bool) -> GrepOptions {
        self.recurse_submodules = Some(yes);
        self
    }

    /// `--textconv`: search the output of the `textconv` command of a
    /// file's diff driver (`diff=<driver>` attribute,
    /// `diff.<driver>.textconv`) instead of its contents.
    #[must_use]
    pub fn textconv(mut self, yes: bool) -> GrepOptions {
        self.textconv = yes;
        self
    }

    /// `-p` (`--show-function`): before each group of lines, the function
    /// header line above the first selected one
    /// ([`GrepLine::is_function`]). Function headers are recognised by
    /// the `funcname`/`xfuncname` of the file's diff driver, else by git's
    /// default rule (a line starting with a letter, `_` or `$`).
    #[must_use]
    pub fn show_function(mut self, yes: bool) -> GrepOptions {
        self.show_function = yes;
        self
    }

    /// `-W` (`--function-context`): the whole function around each
    /// selected line (from the comment lines before its header to the
    /// next function).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let opts = rgit::GrepOptions::new().pattern("unwrap").function_context(true);
    /// for file in repo.grep(opts)? {
    ///     let file = file?;
    ///     for line in file.lines() {
    ///         let sep = if line.is_function() { '=' } else if line.is_context() { '-' } else { ':' };
    ///         println!("{}{sep}{}{sep}{}", file.path(), line.number(), line.text());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn function_context(mut self, yes: bool) -> GrepOptions {
        self.function_context = yes;
        self
    }

    /// `--max-depth <n>`: only files at most `n` directories below a
    /// pathspec without wildcards (pathspecs with wildcards do not
    /// limit). `0` searches the pathspec's own directory only.
    #[must_use]
    pub fn max_depth(mut self, depth: usize) -> GrepOptions {
        self.max_depth = Some(depth);
        self
    }
}

/// A line of a [`GrepFile`]: selected or context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrepLine<'a> {
    number: usize,
    column: Option<usize>,
    function: bool,
    text: &'a BStr,
}

impl<'a> GrepLine<'a> {
    /// The line number, from 1.
    #[must_use]
    pub fn number(&self) -> usize {
        self.number
    }

    /// For a selected line, the byte column (from 1) of the first match
    /// of any pattern in it, as `git grep --column` shows it (1 when the
    /// line was selected without a match, with
    /// [`invert`](GrepOptions::invert)); `None` for a context line.
    #[must_use]
    pub fn column(&self) -> Option<usize> {
        self.column
    }

    /// Whether the line is context around a selected line (function
    /// header lines count as context).
    #[must_use]
    pub fn is_context(&self) -> bool {
        self.column.is_none()
    }

    /// Whether the line is a function header shown for
    /// [`GrepOptions::show_function`] or [`GrepOptions::function_context`]
    /// (git's separator `=`).
    #[must_use]
    pub fn is_function(&self) -> bool {
        self.function
    }

    /// The text of the line, without its newline.
    #[must_use]
    pub fn text(&self) -> &'a BStr {
        self.text
    }
}

/// Where a line is in [`GrepFile`]'s data.
#[derive(Debug, Clone, Copy)]
struct LineSpan {
    start: usize,
    end: usize,
    number: usize,
    column: Option<usize>,
    function: bool,
}

/// A file with selected lines, handed out by [`GrepMatches`].
#[derive(Debug, Clone)]
pub struct GrepFile {
    path: BString,
    data: Vec<u8>,
    binary: bool,
    count: usize,
    lines: Vec<LineSpan>,
}

impl GrepFile {
    /// The path relative to the top of the work tree (or of the tree).
    #[must_use]
    pub fn path(&self) -> &BStr {
        self.path.as_bstr()
    }

    /// Whether the file is binary (a NUL in its first 8000 bytes, or as
    /// its `diff` attribute says). git prints `Binary file <path>
    /// matches` for it, and [`lines`](GrepFile::lines) is empty. Always
    /// false with [`GrepOptions::text`].
    #[must_use]
    pub fn is_binary(&self) -> bool {
        self.binary
    }

    /// The number of selected lines (what `git grep -c` prints; at most
    /// [`GrepOptions::max_count`], 1 with
    /// [`GrepOptions::files_with_matches`]).
    #[must_use]
    pub fn match_count(&self) -> usize {
        self.count
    }

    /// The selected lines and their context, in file order.
    #[must_use]
    pub fn lines(&self) -> GrepLines<'_> {
        GrepLines {
            data: &self.data,
            spans: self.lines.iter(),
        }
    }
}

/// The lines of a [`GrepFile`] ([`GrepFile::lines`]).
#[derive(Debug, Clone)]
pub struct GrepLines<'a> {
    data: &'a [u8],
    spans: std::slice::Iter<'a, LineSpan>,
}

impl<'a> Iterator for GrepLines<'a> {
    type Item = GrepLine<'a>;

    fn next(&mut self) -> Option<GrepLine<'a>> {
        let s = self.spans.next()?;
        Some(GrepLine {
            number: s.number,
            column: s.column,
            function: s.function,
            text: self.data[s.start..s.end].as_bstr(),
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.spans.size_hint()
    }
}

impl ExactSizeIterator for GrepLines<'_> {}

/// Where the files of one repository come from.
enum Walk {
    Index {
        index: Box<Index>,
        walk: IndexWalk,
        root: Option<PathBuf>,
    },
    Tree(TreeWalk),
    /// Files found in a directory (untracked files, `--no-index`).
    Files {
        root: PathBuf,
        files: std::vec::IntoIter<Vec<u8>>,
    },
}

/// The walk of the searched repository or of a submodule.
struct Frame {
    /// The submodule's repository (`None`: the searched one).
    repo: Option<Box<Repository>>,
    walk: Walk,
    /// Where the frame's files are below the searched top (with a `/`;
    /// empty for the top). Tree walks have it in their paths already.
    base: Vec<u8>,
}

/// The files with matches of a [`Repository::grep`], one at a time, in
/// the order git prints them. Files are read and searched only as the
/// iterator is advanced.
pub struct GrepMatches<'r> {
    repo: &'r Repository,
    matcher: Matcher,
    pathspec: Pathspec,
    /// The `diff` attribute (`None` for [`GrepSource::Directory`]).
    attrs: Option<AttributeChecker<'r>>,
    /// Walks still to finish, innermost last.
    stack: Vec<Frame>,
    context: Context,
    max_count: Option<usize>,
    files_with_matches: bool,
    text: bool,
    textconv: bool,
    recurse_submodules: bool,
    exclude_standard: bool,
    max_depth: Option<usize>,
    /// Function name rules of the drivers met so far.
    funcnames: HashMap<Vec<u8>, FuncName>,
    /// `--untracked`: the top of the work tree and the untracked files
    /// still to search, in path order.
    untracked: Option<(PathBuf, std::iter::Peekable<std::vec::IntoIter<Vec<u8>>>)>,
    /// A tracked file read while untracked files sorting before it come
    /// first.
    held: Option<(Vec<u8>, Vec<u8>)>,
    cancel: Option<Cancel>,
    limits: Limits,
}

/// The caps of a search, what it has used and where it stopped.
struct Limits {
    max_files: Option<usize>,
    max_matches: Option<usize>,
    max_bytes: Option<u64>,
    time_budget: Option<Duration>,
    started: Instant,
    after: Option<Vec<u8>>,
    files: usize,
    matches: usize,
    bytes: u64,
    cursor: Option<Vec<u8>>,
    stopped: Option<GrepStop>,
}

impl Limits {
    fn new(options: &GrepOptions) -> Limits {
        Limits {
            max_files: options.max_files,
            max_matches: options.max_matches,
            max_bytes: options.max_bytes,
            time_budget: options.time_budget,
            started: Instant::now(),
            after: options.resume_after.as_ref().map(|c| c.to_vec()),
            files: 0,
            matches: 0,
            bytes: 0,
            cursor: options.resume_after.as_ref().map(|c| c.to_vec()),
            stopped: None,
        }
    }

    /// Whether a cap is reached, before the next file is read.
    fn reached(&self) -> Option<GrepStop> {
        if self.max_files.is_some_and(|n| self.files >= n) {
            Some(GrepStop::MaxFiles)
        } else if self.max_matches.is_some_and(|n| self.matches >= n) {
            Some(GrepStop::MaxMatches)
        } else if self.max_bytes.is_some_and(|n| self.bytes >= n) {
            Some(GrepStop::MaxBytes)
        } else if self
            .time_budget
            .is_some_and(|b| self.started.elapsed() >= b)
        {
            Some(GrepStop::TimeBudget)
        } else {
            None
        }
    }
}

impl std::fmt::Debug for GrepMatches<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrepMatches").finish_non_exhaustive()
    }
}

fn invalid(argument: impl Into<String>, message: impl Into<String>) -> Error {
    Error::InvalidArgument {
        argument: argument.into(),
        message: message.into(),
    }
}

impl Repository {
    /// Search the contents of files, like `git grep`.
    ///
    /// The result is an iterator of the files with selected lines
    /// ([`GrepFile`]), each with its lines; it reads one file at a time and
    /// keeps nothing of the files it has handed out.
    ///
    /// Of the `grep.*` settings `grep.patternType` and
    /// `grep.extendedRegexp` apply (when no [`GrepOptions::syntax`] is
    /// given); `grep.lineNumber`, `grep.column` and `grep.fullName` are
    /// about printing (the library always gives numbers, columns and full
    /// paths), `grep.threads` about threads (the search runs on the
    /// caller's thread), and `grep.fallbackToNoIndex` about running
    /// outside a repository ([`GrepSource::Directory`] is the explicit
    /// form). `-O` is [`Repository::grep_open_files`].
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new())?;
    /// # std::fs::write(dir.path().join("hello.txt"), "hello\nworld\n").unwrap();
    /// # repo.add(["hello.txt"], rgit::AddOptions::new())?;
    /// let opts = rgit::GrepOptions::new().pattern("wor").source(rgit::GrepSource::Index);
    /// for file in repo.grep(opts)? {
    ///     let file = file?;
    ///     for line in file.lines() {
    ///         println!("{}:{}:{}", file.path(), line.number(), line.text());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] when there is no pattern, the
    /// expression is incomplete (git's messages: `--and not followed by
    /// pattern expression` ...), a pattern does not compile (`command
    /// line, '<pattern>': <reason>`), a pathspec is not valid, or
    /// [`GrepOptions::untracked`] comes with another source than the work
    /// tree or with [`GrepOptions::recurse_submodules`];
    /// [`Error::BareRepository`] for [`GrepSource::WorkTree`] without a
    /// work tree; the errors of [`Repository::rev_parse`] for
    /// [`GrepSource::Tree`]; [`Error::Corrupt`] if the index cannot be
    /// read. While iterating: [`Error::Corrupt`] for a tree that cannot be
    /// read, [`Error::Conversion`] for a failing textconv command,
    /// [`Error::Config`] for a driver pattern that does not compile,
    /// [`Error::Cancelled`].
    pub fn grep(&self, options: GrepOptions) -> Result<GrepMatches<'_>> {
        let limits = Limits::new(&options);
        let (expr, patterns) = rgit_porcelain::grep::pattern::parse(&options.tokens)
            .map_err(|message| invalid(String::new(), message))?;
        let syntax = match options.syntax {
            Some(PatternSyntax::Basic) => Syntax::Basic,
            Some(PatternSyntax::Extended) => Syntax::Extended,
            Some(PatternSyntax::Fixed) => Syntax::Fixed,
            Some(PatternSyntax::Perl) => Syntax::Perl,
            None => Syntax::configured(&self.config),
        };
        let utf8 = rgit_porcelain::grep::pattern::utf8_locale(&*self.env);
        let mut atoms = Vec::with_capacity(patterns.len());
        for p in patterns {
            let compiled = if syntax != Syntax::Perl && p.contains('\0') {
                Err(msg::NUL_IN_PATTERN.to_string())
            } else {
                Atom::new(&p, syntax, options.ignore_case, options.word, utf8).map_err(|reason| {
                    let line =
                        Atom::failing_line(&p, syntax, options.ignore_case, options.word, utf8);
                    msg::bad_pattern("command line", line, &reason)
                })
            };
            atoms.push(compiled.map_err(|message| invalid(p, message))?);
        }
        let matcher = Matcher::new(expr, atoms, options.all_match, options.invert);

        let recurse_submodules = options.recurse_submodules.unwrap_or_else(|| {
            self.config
                .bool("submodule.recurse")
                .ok()
                .flatten()
                .unwrap_or(false)
        });
        if options.untracked {
            let other = match &options.source {
                GrepSource::WorkTree => None,
                GrepSource::Index => Some("--cached"),
                GrepSource::Directory(_) => Some("--no-index"),
                GrepSource::Tree(_) => {
                    return Err(invalid("--untracked", msg::NO_INDEX_WITH_REVS));
                }
            };
            if let Some(other) = other {
                let (a, b) = if other == "--cached" {
                    ("--untracked", other)
                } else {
                    (other, "--untracked")
                };
                return Err(invalid("--untracked", msg::options_together(a, b)));
            }
            if recurse_submodules {
                return Err(invalid("--untracked", msg::UNTRACKED_WITH_SUBMODULES));
            }
        }

        let directory = match &options.source {
            GrepSource::Directory(dir) => Some(dir.clone()),
            _ => None,
        };
        let walk = match &options.source {
            GrepSource::WorkTree => Walk::Index {
                index: Box::new(self.read_index()?),
                walk: IndexWalk::new(true),
                root: Some(self.require_work_dir()?.to_path_buf()),
            },
            GrepSource::Index => Walk::Index {
                index: Box::new(self.read_index()?),
                walk: IndexWalk::new(false),
                root: None,
            },
            GrepSource::Tree(rev) => {
                let mut spec = rev.clone();
                spec.extend_from_slice(b"^{tree}");
                Walk::Tree(TreeWalk::new(self.rev_parse(spec)?, b""))
            }
            // The files are listed once the pathspec is known.
            GrepSource::Directory(dir) => Walk::Files {
                root: dir.clone(),
                files: Vec::new().into_iter(),
            },
        };
        let root = match &directory {
            Some(dir) => Some(dir.as_os_str().as_encoded_bytes().to_vec()),
            None => self
                .work_dir()
                .map(|w| w.as_os_str().as_encoded_bytes().to_vec()),
        };
        let popts = ParseOptions {
            root,
            ..ParseOptions::default()
        };
        let paths = if options.paths.is_empty() {
            vec![BString::from(".")]
        } else {
            options.paths
        };
        let pathspec = Pathspec::parse(&paths, &popts).map_err(|e| {
            invalid(
                paths
                    .iter()
                    .map(|p| p.to_str_lossy())
                    .collect::<Vec<_>>()
                    .join(" "),
                e.to_string(),
            )
        })?;
        let attrs = match directory {
            Some(_) => None,
            None => Some(self.attribute_checker(["diff"], AttributeSource::WorkTree)?),
        };
        let max_count = if options.files_with_matches {
            Some(options.max_count.unwrap_or(1).min(1))
        } else {
            options.max_count
        };
        let mut matches = GrepMatches {
            repo: self,
            matcher,
            pathspec,
            attrs,
            stack: Vec::new(),
            context: Context {
                before: options.before,
                after: options.after,
                show_function: options.show_function,
                function_context: options.function_context,
            },
            max_count,
            files_with_matches: options.files_with_matches,
            text: options.text,
            textconv: options.textconv,
            recurse_submodules,
            exclude_standard: options.exclude_standard.unwrap_or(false),
            max_depth: options.max_depth,
            funcnames: HashMap::new(),
            untracked: None,
            held: None,
            cancel: options.cancel,
            limits,
        };
        let walk = match walk {
            Walk::Files { root, .. } => {
                let ex = options
                    .exclude_standard
                    .unwrap_or(false)
                    .then(|| self.directory_excludes(&root));
                let files = matches.untracked_files(&root, ex, |_| false);
                Walk::Files {
                    root,
                    files: files.into_iter(),
                }
            }
            walk => walk,
        };
        matches.exclude_standard = options.exclude_standard.unwrap_or(true);
        matches.stack.push(Frame {
            repo: None,
            walk,
            base: Vec::new(),
        });
        if options.untracked {
            // Listed now, searched in path order among the tracked files.
            if let Some(Frame {
                walk:
                    Walk::Index {
                        index,
                        root: Some(root),
                        ..
                    },
                ..
            }) = matches.stack.first()
            {
                let ex = matches.exclude_standard.then(|| self.excludes(root));
                let tracked: HashSet<&[u8]> = index.entries().iter().map(|e| e.path()).collect();
                let files = matches.untracked_files(root, ex, |p| tracked.contains(p));
                matches.untracked = Some((root.clone(), files.into_iter().peekable()));
            }
        }
        Ok(matches)
    }

    /// The ignore rules of `git grep --no-index --exclude-standard` in
    /// `dir`: its `.gitignore` files and `core.excludesFile`.
    fn directory_excludes(&self, dir: &Path) -> Excludes {
        let mut ex = Excludes::new(dir.to_path_buf());
        ex.set_per_directory(b".gitignore".to_vec());
        let env = &*self.env;
        let file = match self.config.path("core.excludesfile", env) {
            Ok(Some(p)) => Some(p),
            _ => rgit_worktree::ignore::default_excludes_file(|k| env.var(k)),
        };
        if let Some(f) = file {
            let shown = f.as_os_str().as_encoded_bytes().to_vec();
            let _ = ex.add_file(&f, shown);
        }
        ex
    }

    /// `git grep -O[<pager>]` (`--open-files-in-pager`): the command that
    /// opens `files` (paths relative to the top of the work tree, such as
    /// those of a [`Repository::grep`] with
    /// [`GrepOptions::files_with_matches`]) in `pager`, or the configured
    /// pager (`GIT_PAGER`, `core.pager`, `PAGER`) when `None`. For `less`
    /// and `vi` the command jumps to `pattern` (give it when there is one
    /// pattern). `None` when there is no pager or it is `cat`. The caller
    /// runs the command (it starts in the top of the work tree).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let opts = rgit::GrepOptions::new().pattern("TODO").files_with_matches(true);
    /// let files = repo
    ///     .grep(opts)?
    ///     .map(|f| f.map(|f| f.path().to_owned()))
    ///     .collect::<rgit::Result<Vec<_>>>()?;
    /// if let Some(mut command) = repo.grep_open_files(None, &files, Some("TODO")) {
    ///     command.status().expect("the pager runs");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn grep_open_files(
        &self,
        pager: Option<&str>,
        files: &[BString],
        pattern: Option<&str>,
    ) -> Option<std::process::Command> {
        let pager = match pager {
            Some(p) => p.to_owned(),
            None => match self.env.var("GIT_PAGER") {
                Some(p) => p.to_string_lossy().into_owned(),
                None => rgit_ident::editor::pager(&self.config, &*self.env).ok()?,
            },
        };
        if pager.is_empty() || pager == "cat" || files.is_empty() {
            return None;
        }
        let names: Vec<Vec<u8>> = files.iter().map(|f| f.to_vec()).collect();
        let args = rgit_porcelain::grep::open_files_args(&pager, &names, pattern);
        let refs: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsString::as_os_str).collect();
        let mut cmd = rgit_ident::editor::shell_command(&pager, &refs);
        self.repo.child_env.apply(&mut cmd);
        if let Some(top) = self.work_dir() {
            cmd.current_dir(top);
        }
        Some(cmd)
    }
}

impl GrepMatches<'_> {
    /// Whether `path` (below the searched top) is to be searched.
    fn wanted(&self, path: &[u8]) -> bool {
        self.limits.after.as_deref().is_none_or(|a| path > a)
            && self.pathspec.match_path(path).is_some()
            && self.max_depth.is_none_or(|d| {
                within_depth(&self.pathspec, path, i32::try_from(d).unwrap_or(i32::MAX))
            })
    }

    /// The files below `root` the walk finds (sorted, without `.git`),
    /// wanted and not `skip`ped.
    fn untracked_files(
        &self,
        root: &Path,
        mut ex: Option<Excludes>,
        skip: impl Fn(&[u8]) -> bool,
    ) -> Vec<Vec<u8>> {
        let start = self.pathspec.common_prefix().to_vec();
        let start = match start.iter().rposition(|&b| b == b'/') {
            Some(i) => start[..=i].to_vec(),
            None => Vec::new(),
        };
        let precompose = Precompose::new(
            rgit_worktree::precompose::supported()
                && self
                    .repo
                    .config
                    .bool("core.precomposeunicode")
                    .ok()
                    .flatten()
                    .unwrap_or(false),
        );
        let mut files = Vec::new();
        walk_dir(
            root,
            &start,
            precompose,
            &mut ex,
            &self.pathspec,
            &mut files,
        );
        files.retain(|p| !skip(p) && self.wanted(p));
        // Byte order of the full paths, as the index (git sorts the files
        // it finds so).
        files.sort_unstable();
        files
    }

    /// The next file to search: its path (below the searched top) and
    /// content; untracked files in path order among the tracked ones.
    fn next_file(&mut self) -> Option<Result<(Vec<u8>, Vec<u8>)>> {
        if self.untracked.is_none() {
            return self.next_walked();
        }
        let mut held = match self.held.take() {
            Some(h) => Some(h),
            None => match self.next_walked() {
                Some(Ok(h)) => Some(h),
                Some(Err(e)) => return Some(Err(e)),
                None => None,
            },
        };
        let (root, files) = self.untracked.as_mut().expect("untracked");
        loop {
            let first = match (&held, files.peek()) {
                (Some(h), Some(u)) => u < &h.0,
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (None, None) => return None,
            };
            if !first {
                return held.take().map(Ok);
            }
            let path = files.next().expect("peeked");
            if let Ok(data) = std::fs::read(source::os_path(root, &path)) {
                self.held = held;
                return Some(Ok((path, data)));
            }
        }
    }

    /// The next file of the walks (tracked files, trees, directories).
    fn next_walked(&mut self) -> Option<Result<(Vec<u8>, Vec<u8>)>> {
        loop {
            let depth = self.stack.len();
            let frame = self.stack.last_mut()?;
            let repo: &Repository = frame.repo.as_deref().unwrap_or(self.repo);
            let odb = &repo.odb;
            let pathspec = &self.pathspec;
            let max_depth = self.max_depth;
            let after = self.limits.after.as_deref();
            let wanted = |p: &[u8]| {
                after.is_none_or(|a| p > a)
                    && pathspec.match_path(p).is_some()
                    && max_depth.is_none_or(|d| {
                        within_depth(pathspec, p, i32::try_from(d).unwrap_or(i32::MAX))
                    })
            };
            let base = frame.base.clone();
            match &mut frame.walk {
                Walk::Index { index, walk, root } => {
                    let Some(item) =
                        walk.next(index.entries(), |p| wanted(&join(&base, p)), |_| false)
                    else {
                        self.stack.pop();
                        continue;
                    };
                    match item {
                        // Libraries read expanded indexes.
                        IndexItem::SparseDir(_) => continue,
                        IndexItem::Submodule(e) => {
                            if !self.recurse_submodules || depth > 64 {
                                continue;
                            }
                            let mut path = join(&base, e.path()).into_owned();
                            if pathspec.dir_interest(&path) == DirInterest::None {
                                continue;
                            }
                            let rel = e.path().to_vec();
                            let checked_out = root.is_some();
                            let index_ref: &Index = index;
                            let Some(sub) =
                                open_submodule(repo, Some(index_ref), &rel, checked_out)
                            else {
                                continue;
                            };
                            let sub_index = match sub.read_index() {
                                Ok(i) => i,
                                Err(e) => return Some(Err(e)),
                            };
                            let sub_root = sub.work_dir().map(Path::to_path_buf);
                            path.push(b'/');
                            self.stack.push(Frame {
                                walk: Walk::Index {
                                    index: Box::new(sub_index),
                                    walk: IndexWalk::new(checked_out),
                                    root: if checked_out { sub_root } else { None },
                                },
                                repo: Some(sub),
                                base: path,
                            });
                        }
                        IndexItem::File {
                            entry,
                            from_worktree,
                        } => {
                            let data = match root {
                                Some(r) if from_worktree => read_worktree_file(r, entry.path()),
                                _ => odb.read(&entry.id).ok().flatten().map(|o| o.data),
                            };
                            if let Some(data) = data {
                                return Some(Ok((join(&base, entry.path()).into_owned(), data)));
                            }
                        }
                    }
                }
                Walk::Tree(walk) => {
                    let read = |id: &ObjectId| match odb.read_object(id) {
                        Ok(Some(rgit_object::Object::Tree(t))) => Some(t.entries),
                        _ => None,
                    };
                    let dirs = |p: &[u8]| pathspec.dir_interest(p) != DirInterest::None;
                    let item = match walk.next(read, dirs) {
                        None => {
                            self.stack.pop();
                            continue;
                        }
                        Some(Err(id)) => {
                            return Some(Err(Error::corrupt_message(msg::unable_to_read(
                                &id.to_hex(),
                            ))));
                        }
                        Some(Ok(item)) => item,
                    };
                    if item.submodule {
                        if !self.recurse_submodules || depth > 64 {
                            continue;
                        }
                        if pathspec.dir_interest(item.path) == DirInterest::None {
                            continue;
                        }
                        let mut path = item.path.to_vec();
                        let commit = item.id;
                        let rel = &path[base.len()..];
                        let Some(sub) = open_submodule(repo, None, rel, false) else {
                            continue;
                        };
                        let tree = match sub.odb.read_object(&commit) {
                            Ok(Some(rgit_object::Object::Commit(c))) => c.tree().ok(),
                            _ => None,
                        };
                        let Some(tree) = tree else {
                            continue;
                        };
                        path.push(b'/');
                        self.stack.push(Frame {
                            walk: Walk::Tree(TreeWalk::new(tree, &path)),
                            repo: Some(sub),
                            base: path,
                        });
                        continue;
                    }
                    if !wanted(item.path) {
                        continue;
                    }
                    if let Some(o) = odb.read(&item.id).ok().flatten() {
                        return Some(Ok((item.path.to_vec(), o.data)));
                    }
                }
                Walk::Files { root, files } => {
                    let Some(path) = files.next() else {
                        self.stack.pop();
                        continue;
                    };
                    if let Ok(data) = std::fs::read(source::os_path(root, &path)) {
                        return Some(Ok((path, data)));
                    }
                }
            }
        }
    }

    /// Nothing more to hand out (after an error).
    fn stop(&mut self) {
        self.stack.clear();
        self.held = None;
        self.untracked = None;
    }

    /// Reads the function name rule of driver `drv` once.
    fn load_funcname(&mut self, drv: &[u8]) -> Result<()> {
        if !self.funcnames.contains_key(drv) {
            let f =
                rgit_porcelain::grep::funcname_of(&self.repo.config, drv).map_err(Error::config)?;
            self.funcnames.insert(drv.to_vec(), f);
        }
        Ok(())
    }

    /// Search one file; `None` when nothing is selected.
    fn search(&mut self, path: Vec<u8>, data: Vec<u8>) -> Result<Option<GrepFile>> {
        let (binary_attr, driver) = match &mut self.attrs {
            Some(attrs) => {
                let (b, d) = core::diff_attribute(attrs.first_state(&path), &self.repo.config);
                (b, d.map(<[u8]>::to_vec))
            }
            None => (None, None),
        };
        // `--textconv`: the driver's output is searched, as text.
        let textconv_cmd = driver.as_deref().filter(|_| self.textconv).and_then(|d| {
            let key = format!("diff.{}.textconv", String::from_utf8_lossy(d));
            self.repo
                .config
                .string(&key)
                .ok()
                .flatten()
                .map(|v| v.to_string())
        });
        let (data, binary_attr) = match textconv_cmd {
            Some(cmd) => {
                let converted = rgit_porcelain::grep::run_textconv(
                    &cmd,
                    &data,
                    &self.repo.temp_dir(),
                    &self.repo.repo.child_env,
                )
                .map_err(|message| Error::Conversion {
                    path: path.clone().into(),
                    message,
                    diagnostics: Vec::new(),
                })?;
                (converted, Some(false))
            }
            None => (data, binary_attr),
        };
        let binary = !self.text && binary_attr.unwrap_or_else(|| core::looks_binary(&data));
        let found = core::search(&self.matcher, &data, self.max_count, self.context.after);
        if found.count == 0 {
            return Ok(None);
        }
        let mut lines = Vec::new();
        if !self.files_with_matches && !binary {
            let wants_func = self.context.show_function || self.context.function_context;
            let ctx = self.context;
            let drv = driver.as_deref().filter(|_| wants_func);
            if let Some(d) = drv {
                self.load_funcname(d)?;
            }
            let funcname = match drv {
                Some(d) => &self.funcnames[d],
                None => &FuncName::Default,
            };
            let base = data.as_ptr() as usize;
            let matcher = &self.matcher;
            core::shown_lines(&found.lines, &found.selected, &ctx, funcname, |i, kind| {
                let text = found.lines[i];
                let start = text.as_ptr() as usize - base;
                lines.push(LineSpan {
                    start,
                    end: start + text.len(),
                    number: i + 1,
                    column: (kind == LineKind::Selected).then(|| matcher.column(text)),
                    function: kind == LineKind::Function,
                });
                true
            });
        }
        let count = found.count;
        let keep = !lines.is_empty();
        Ok(Some(GrepFile {
            path: path.into(),
            data: if keep { data } else { Vec::new() },
            binary,
            count,
            lines,
        }))
    }
}

/// `base` and `p` joined (`p` itself when `base` is empty).
fn join<'a>(base: &[u8], p: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
    if base.is_empty() {
        std::borrow::Cow::Borrowed(p)
    } else {
        std::borrow::Cow::Owned([base, p].concat())
    }
}

/// The repository of the active submodule at `path` (relative to the top
/// of `repo`) when it is checked out, else (without `checked_out`) its
/// repository in `repo`'s `modules` directory. `None` for an inactive
/// submodule (`submodule.<name>.active`, `submodule.active`,
/// `submodule.<name>.url`) or one without a repository.
fn open_submodule(
    repo: &Repository,
    index: Option<&Index>,
    path: &[u8],
    checked_out: bool,
) -> Option<Box<Repository>> {
    let name = rgit_porcelain::submodule::read_gitmodules(&repo.repo, index)
        .ok()
        .and_then(|(gm, _)| gm.by_path(path).map(|s| s.name.to_vec()))
        .unwrap_or_else(|| path.to_vec());
    if !rgit_submodule::is_active(&repo.config, &name, path) {
        return None;
    }
    let mut options = OpenOptions::new();
    options.env = std::sync::Arc::clone(&repo.env);
    if let Some(top) = repo.work_dir() {
        let dir = source::os_path(top, path);
        if rgit_submodule::gitdir::git_dir_of(&dir).is_some() {
            return options.open(&dir).ok().map(Box::new);
        }
    }
    if checked_out {
        return None;
    }
    let dir = source::os_path(&repo.common_dir().join("modules"), &name);
    if !dir.join("HEAD").exists() {
        return None;
    }
    options.open(&dir).ok().map(Box::new)
}

impl Iterator for GrepMatches<'_> {
    type Item = Result<GrepFile>;

    fn next(&mut self) -> Option<Result<GrepFile>> {
        loop {
            if self.stack.is_empty() && self.held.is_none() && self.untracked.is_none() {
                return None;
            }
            if let Some(c) = &self.cancel {
                if let Err(e) = c.check() {
                    self.stop();
                    return Some(Err(e.into()));
                }
            }
            if let Some(why) = self.limits.reached() {
                self.limits.stopped = Some(why);
                self.stop();
                return None;
            }
            let (path, data) = match self.next_file()? {
                Ok(file) => file,
                Err(e) => {
                    self.stop();
                    return Some(Err(e));
                }
            };
            self.limits.bytes += data.len() as u64;
            self.limits.cursor = Some(path.clone());
            match self.search(path, data) {
                Ok(Some(file)) => {
                    self.limits.files += 1;
                    self.limits.matches += file.match_count();
                    return Some(Ok(file));
                }
                Ok(None) => {}
                Err(e) => {
                    self.stop();
                    return Some(Err(e));
                }
            }
        }
    }
}

impl GrepMatches<'_> {
    /// Why the search ended before every file was looked at: `None` while
    /// it runs and when it went through all files. Set by the call of
    /// `next` that returned `None`; the search may still have found
    /// nothing more if it stopped on the last files.
    #[must_use]
    pub fn stopped(&self) -> Option<GrepStop> {
        self.limits.stopped
    }

    /// The cursor to continue from: the path of the last file that was
    /// read and searched (whether it had matches or not), or the
    /// [`resume_after`](GrepOptions::resume_after) cursor when no file was
    /// searched yet. Opaque to callers; pass it to
    /// [`GrepOptions::resume_after`].
    #[must_use]
    pub fn cursor(&self) -> Option<&BStr> {
        self.limits.cursor.as_deref().map(<[u8]>::as_bstr)
    }
}

// The code of the guide is compiled with the doc tests.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/library/grep.md")]
struct GrepGuide;
