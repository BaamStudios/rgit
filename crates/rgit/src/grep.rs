// SPDX-License-Identifier: MIT
//! Searching file contents (`git grep`; ADR 0005, step 6, #728).
//!
//! The work is done by the code the command line uses:
//! `rgit_porcelain::grep` compiles the patterns and their expression,
//! selects the lines of a file, adds the context around them and walks
//! the index and trees. This module only feeds it files and hands out
//! the result one file at a time.

use std::path::PathBuf;

use bstr::{BStr, BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_index::Index;
use rgit_pathspec::{ParseOptions, Pathspec};
use rgit_porcelain::grep::pattern::{Atom, Matcher, Syntax, Token};
use rgit_porcelain::grep::source::{IndexItem, IndexWalk, TreeWalk, read_worktree_file};
use rgit_porcelain::grep::{self as core, Context, FuncName, LineKind};
use rgit_porcelain::messages::grep as msg;

use crate::{AttributeChecker, AttributeSource, Cancel, Error, PatternSyntax, Repository, Result};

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
    syntax: PatternSyntax,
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

    /// How the patterns are written (`-G`, the default; `-E`, `-F`,
    /// `-P`). `grep.patternType` is not consulted.
    #[must_use]
    pub fn syntax(mut self, syntax: PatternSyntax) -> GrepOptions {
        self.syntax = syntax;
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
}

/// A line of a [`GrepFile`]: selected or context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrepLine<'a> {
    number: usize,
    column: Option<usize>,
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

    /// Whether the line is context around a selected line.
    #[must_use]
    pub fn is_context(&self) -> bool {
        self.column.is_none()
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
            text: self.data[s.start..s.end].as_bstr(),
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.spans.size_hint()
    }
}

impl ExactSizeIterator for GrepLines<'_> {}

/// Where the files come from.
enum Walk {
    Index {
        index: Box<Index>,
        walk: IndexWalk,
        root: Option<PathBuf>,
    },
    Tree(TreeWalk),
    Done,
}

/// The files with matches of a [`Repository::grep`], one at a time, in
/// the order git prints them. Files are read and searched only as the
/// iterator is advanced.
pub struct GrepMatches<'r> {
    repo: &'r Repository,
    matcher: Matcher,
    pathspec: Pathspec,
    attrs: AttributeChecker<'r>,
    walk: Walk,
    context: Context,
    max_count: Option<usize>,
    files_with_matches: bool,
    text: bool,
    cancel: Option<Cancel>,
}

impl std::fmt::Debug for GrepMatches<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrepMatches").finish_non_exhaustive()
    }
}

impl Repository {
    /// Search the contents of files, like `git grep`.
    ///
    /// The result is an iterator of the files with selected lines
    /// ([`GrepFile`]), each with its lines; it reads one file at a time and
    /// keeps nothing of the files it has handed out.
    ///
    /// Not covered (left to the command line): untracked files,
    /// `--no-index`, submodules, `--textconv`, function context (`-p`,
    /// `-W`), `--max-depth`, `grep.*` configuration.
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
    /// line, '<pattern>': <reason>`) or a pathspec is not valid;
    /// [`Error::BareRepository`] for [`GrepSource::WorkTree`] without a
    /// work tree; the errors of [`Repository::rev_parse`] for
    /// [`GrepSource::Tree`]; [`Error::Corrupt`] if the index cannot be
    /// read. While iterating: [`Error::Corrupt`] for a tree that cannot be
    /// read, [`Error::Cancelled`].
    pub fn grep(&self, options: GrepOptions) -> Result<GrepMatches<'_>> {
        let (expr, patterns) =
            rgit_porcelain::grep::pattern::parse(&options.tokens).map_err(|message| {
                Error::InvalidArgument {
                    argument: String::new(),
                    message,
                }
            })?;
        let syntax = match options.syntax {
            PatternSyntax::Basic => Syntax::Basic,
            PatternSyntax::Extended => Syntax::Extended,
            PatternSyntax::Fixed => Syntax::Fixed,
            PatternSyntax::Perl => Syntax::Perl,
        };
        let utf8 = rgit_porcelain::grep::pattern::utf8_locale(&*self.env);
        let mut atoms = Vec::with_capacity(patterns.len());
        for p in patterns {
            let compiled = if syntax != Syntax::Perl && p.contains('\0') {
                Err(msg::NUL_IN_PATTERN.to_string())
            } else {
                Atom::new(&p, syntax, options.ignore_case, options.word, utf8)
                    .map_err(|reason| msg::bad_pattern(&p, &reason))
            };
            atoms.push(compiled.map_err(|message| Error::InvalidArgument {
                argument: p,
                message,
            })?);
        }
        let matcher = Matcher::new(expr, atoms, options.all_match, options.invert);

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
        };
        let popts = ParseOptions {
            root: self
                .work_dir()
                .map(|w| w.as_os_str().as_encoded_bytes().to_vec()),
            ..ParseOptions::default()
        };
        let paths = if options.paths.is_empty() {
            vec![BString::from(".")]
        } else {
            options.paths
        };
        let pathspec = Pathspec::parse(&paths, &popts).map_err(|e| Error::InvalidArgument {
            argument: paths
                .iter()
                .map(|p| p.to_str_lossy())
                .collect::<Vec<_>>()
                .join(" "),
            message: e.to_string(),
        })?;
        let attrs = self.attribute_checker(["diff"], AttributeSource::WorkTree)?;
        let max_count = if options.files_with_matches {
            Some(options.max_count.unwrap_or(1).min(1))
        } else {
            options.max_count
        };
        Ok(GrepMatches {
            repo: self,
            matcher,
            pathspec,
            attrs,
            walk,
            context: Context {
                before: options.before,
                after: options.after,
                ..Context::default()
            },
            max_count,
            files_with_matches: options.files_with_matches,
            text: options.text,
            cancel: options.cancel,
        })
    }
}

impl GrepMatches<'_> {
    /// The next file to search: its path and content.
    fn next_file(&mut self) -> Option<Result<(Vec<u8>, Vec<u8>)>> {
        let odb = &self.repo.odb;
        let pathspec = &self.pathspec;
        loop {
            match &mut self.walk {
                Walk::Index { index, walk, root } => {
                    let item = walk.next(index.entries(), |p| pathspec.match_path(p).is_some())?;
                    let IndexItem::File {
                        entry,
                        from_worktree,
                    } = item
                    else {
                        continue;
                    };
                    let data = match root {
                        Some(r) if from_worktree => read_worktree_file(r, entry.path()),
                        _ => odb.read(&entry.id).ok().flatten().map(|o| o.data),
                    };
                    if let Some(data) = data {
                        return Some(Ok((entry.path().to_vec(), data)));
                    }
                }
                Walk::Tree(walk) => {
                    let read = |id: &ObjectId| match odb.read_object(id) {
                        Ok(Some(rgit_object::Object::Tree(t))) => Some(t.entries),
                        _ => None,
                    };
                    let dirs =
                        |p: &[u8]| pathspec.dir_interest(p) != rgit_pathspec::DirInterest::None;
                    match walk.next(read, dirs)? {
                        Err(id) => {
                            return Some(Err(Error::corrupt_message(msg::unable_to_read(
                                &id.to_hex(),
                            ))));
                        }
                        Ok(item) if item.submodule || pathspec.match_path(item.path).is_none() => {}
                        Ok(item) => {
                            if let Some(o) = odb.read(&item.id).ok().flatten() {
                                return Some(Ok((item.path.to_vec(), o.data)));
                            }
                        }
                    }
                }
                Walk::Done => return None,
            }
        }
    }

    /// Search one file; `None` when nothing is selected.
    fn search(&mut self, path: Vec<u8>, data: Vec<u8>) -> Option<GrepFile> {
        let (attr, _) = core::diff_attribute(self.attrs.first_state(&path), &self.repo.config);
        let binary = !self.text && attr.unwrap_or_else(|| core::looks_binary(&data));
        let found = core::search(&self.matcher, &data, self.max_count, self.context.after);
        if found.count == 0 {
            return None;
        }
        let mut lines = Vec::new();
        if !self.files_with_matches && !binary {
            let base = data.as_ptr() as usize;
            let matcher = &self.matcher;
            let ctx = &self.context;
            core::shown_lines(
                &found.lines,
                &found.selected,
                ctx,
                &FuncName::Default,
                |i, kind| {
                    let text = found.lines[i];
                    let start = text.as_ptr() as usize - base;
                    lines.push(LineSpan {
                        start,
                        end: start + text.len(),
                        number: i + 1,
                        column: (kind == LineKind::Selected).then(|| matcher.column(text)),
                    });
                    true
                },
            );
        }
        let count = found.count;
        let keep = !lines.is_empty();
        Some(GrepFile {
            path: path.into(),
            data: if keep { data } else { Vec::new() },
            binary,
            count,
            lines,
        })
    }
}

impl Iterator for GrepMatches<'_> {
    type Item = Result<GrepFile>;

    fn next(&mut self) -> Option<Result<GrepFile>> {
        loop {
            if matches!(self.walk, Walk::Done) {
                return None;
            }
            if let Some(c) = &self.cancel {
                if let Err(e) = c.check() {
                    self.walk = Walk::Done;
                    return Some(Err(e.into()));
                }
            }
            let (path, data) = match self.next_file()? {
                Ok(file) => file,
                Err(e) => {
                    self.walk = Walk::Done;
                    return Some(Err(e));
                }
            };
            if let Some(file) = self.search(path, data) {
                return Some(Ok(file));
            }
        }
    }
}

// The code of the guide is compiled with the doc tests.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/library/grep.md")]
struct GrepGuide;
