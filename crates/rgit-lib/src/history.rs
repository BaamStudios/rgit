// SPDX-License-Identifier: MIT
//! History beyond the plain walk (ADR 0005, step 6, #728): path limiting
//! and text filters for [`Repository::log`], merge bases, `describe` and
//! `blame`.
//!
//! The work is done by the code the command line uses:
//! `rgit_porcelain::history` (TREESAME in the paths of a pathspec),
//! `rgit_revwalk` (the walk, the commit filters, merge bases),
//! `rgit_porcelain::describe` and `rgit_porcelain::blame`.

use std::collections::{HashMap, HashSet};

use bstr::{BStr, BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_pathspec::{ParseOptions, Pathspec};
use rgit_porcelain::blame::{IgnoreRevsError, Scoreboard, Settings, WorkTreeError};
use rgit_porcelain::bloom::{BloomAnswer, BloomFilter};
use rgit_porcelain::describe::{self as porcelain_describe, Name, Names, Search};
use rgit_porcelain::messages::{blame as blame_msg, describe as describe_msg};
use rgit_revwalk::revision::{self, ObjectLookup, Resolver};
use rgit_revwalk::walk::WalkOptions;
use rgit_revwalk::walk::grep::{CommitGrep, GrepOptions, Syntax};

use crate::error::Diagnostic;
use crate::refs::api_name_owned;
use crate::{Cancel, Error, LogOptions, Repository, Result, messages};

/// The syntax of the patterns of [`LogOptions::grep`],
/// [`LogOptions::author`] and [`LogOptions::committer`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PatternSyntax {
    /// POSIX basic regular expressions with the GNU extensions `\+`, `\?`,
    /// `\|`, `\<`, `\>` (git's default).
    #[default]
    Basic,
    /// POSIX extended regular expressions (`-E`).
    Extended,
    /// Fixed strings (`-F`).
    Fixed,
    /// Perl-like regular expressions (`-P`; the syntax of the `regex`
    /// crate).
    Perl,
}

/// The path limiting and text filters of a [`LogOptions`].
#[derive(Debug, Clone, Default)]
pub(crate) struct LogFilters {
    paths: Vec<BString>,
    full_history: bool,
    grep: GrepOptions,
    mailmap: Option<bool>,
}

/// Path limiting and commit filters (`git log -- <path>`, `--grep`,
/// `--author`, `--committer`).
impl LogOptions {
    /// Limit the history to commits that change `path` (a pathspec
    /// relative to the top of the work tree, with git's magic such as
    /// `:(glob)`; several calls add alternatives), like
    /// `git log -- <path>`.
    ///
    /// The history is simplified as git does by default: a commit that
    /// does not change the paths compared with its parent is left out, and
    /// at a merge the walk follows only a parent the merge took the paths
    /// from unchanged, if there is one. See [`LogOptions::full_history`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for commit in repo.log(rgit::LogOptions::new().path("src/lib.rs"))? {
    ///     println!("{}", commit?.summary());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn path(mut self, path: impl AsRef<[u8]>) -> LogOptions {
        self.history.paths.push(path.as_ref().into());
        self
    }

    /// `--full-history`: with [`LogOptions::path`], walk every parent of a
    /// merge, also when the merge took the paths from one of them
    /// unchanged.
    #[must_use]
    pub fn full_history(mut self, full_history: bool) -> LogOptions {
        self.history.full_history = full_history;
        self
    }

    /// `--grep=<pattern>`: only commits with a line of the message that
    /// matches `pattern`. Several patterns are alternatives unless
    /// [`LogOptions::all_match`] is set.
    #[must_use]
    pub fn grep(mut self, pattern: impl Into<String>) -> LogOptions {
        self.history.grep.message.push(pattern.into());
        self
    }

    /// `--author=<pattern>`: only commits whose author (`Name <email>`)
    /// matches `pattern`. Several patterns are alternatives.
    #[must_use]
    pub fn author(mut self, pattern: impl Into<String>) -> LogOptions {
        self.history.grep.author.push(pattern.into());
        self
    }

    /// `--committer=<pattern>`: only commits whose committer
    /// (`Name <email>`) matches `pattern`. Several patterns are
    /// alternatives.
    #[must_use]
    pub fn committer(mut self, pattern: impl Into<String>) -> LogOptions {
        self.history.grep.committer.push(pattern.into());
        self
    }

    /// `--all-match`: every [`LogOptions::grep`] pattern must match.
    #[must_use]
    pub fn all_match(mut self, all_match: bool) -> LogOptions {
        self.history.grep.all_match = all_match;
        self
    }

    /// `--invert-grep`: only commits whose message matches none of the
    /// [`LogOptions::grep`] patterns.
    #[must_use]
    pub fn invert_grep(mut self, invert: bool) -> LogOptions {
        self.history.grep.invert = invert;
        self
    }

    /// `-i` (`--regexp-ignore-case`): the patterns ignore case.
    #[must_use]
    pub fn ignore_case(mut self, ignore_case: bool) -> LogOptions {
        self.history.grep.ignore_case = ignore_case;
        self
    }

    /// The syntax of the patterns (`-E`, `-F`, `-P`).
    /// Match [`LogOptions::author`] and [`LogOptions::committer`] against
    /// the identities as the mailmap maps them (`--[no-]use-mailmap`).
    /// Default: `log.mailmap` (on unless configured off), as `git log`.
    ///
    /// The text filters always see a commit converted to the output
    /// encoding (`i18n.logOutputEncoding`), as git matches it.
    #[must_use]
    pub fn use_mailmap(mut self, on: bool) -> LogOptions {
        self.history.mailmap = Some(on);
        self
    }

    #[must_use]
    pub fn pattern_syntax(mut self, syntax: PatternSyntax) -> LogOptions {
        self.history.grep.syntax = match syntax {
            PatternSyntax::Basic => Syntax::Basic,
            PatternSyntax::Extended => Syntax::Extended,
            PatternSyntax::Fixed => Syntax::Fixed,
            PatternSyntax::Perl => Syntax::Perl,
        };
        self
    }
}

/// The compiled filters of one [`Repository::log`].
pub(crate) struct Filter {
    pathspec: Option<Pathspec>,
    /// The root tree of each commit read so far (with a pathspec).
    trees: HashMap<ObjectId, ObjectId>,
    /// Scratch path of the tree comparison.
    base: Vec<u8>,
    /// The trees compared last (the parent's are the next commit's).
    tree_cache: rgit_porcelain::history::TreeCache,
    grep: Option<CommitGrep>,
    /// The output encoding the text filters match in.
    encoding: Vec<u8>,
    /// Identities are matched through the mailmap.
    mailmap: Option<rgit_porcelain::pretty::Mailmap>,
    /// Changed-path Bloom filters of the commit-graph; set up on first
    /// use (`None` inside: none usable).
    bloom: Option<Option<BloomFilter>>,
}

impl Filter {
    /// The filter for `filters`, `None` without any; sets the walk options
    /// path limiting needs.
    pub(crate) fn new(
        repo: &Repository,
        filters: LogFilters,
        walk: &mut WalkOptions,
    ) -> Result<Option<Filter>> {
        let pathspec = if filters.paths.is_empty() {
            None
        } else {
            let opts = ParseOptions {
                root: repo
                    .work_dir()
                    .map(|w| w.as_os_str().as_encoded_bytes().to_vec()),
                ..ParseOptions::default()
            };
            let spec =
                Pathspec::parse(&filters.paths, &opts).map_err(|e| Error::InvalidArgument {
                    argument: filters
                        .paths
                        .iter()
                        .map(|p| p.to_str_lossy())
                        .collect::<Vec<_>>()
                        .join(" "),
                    message: e.to_string(),
                })?;
            walk.prune = true;
            walk.full_history = filters.full_history;
            Some(spec)
        };
        let grep = if filters.grep.is_empty() {
            None
        } else {
            let first = filters
                .grep
                .message
                .iter()
                .chain(&filters.grep.author)
                .chain(&filters.grep.committer)
                .next()
                .cloned()
                .unwrap_or_default();
            Some(
                CommitGrep::new(&filters.grep).map_err(|message| Error::InvalidArgument {
                    argument: first,
                    message,
                })?,
            )
        };
        if pathspec.is_none() && grep.is_none() {
            return Ok(None);
        }
        let ident_grep = !filters.grep.author.is_empty() || !filters.grep.committer.is_empty();
        let use_mailmap = filters.mailmap.unwrap_or_else(|| {
            repo.config
                .bool("log.mailmap")
                .ok()
                .flatten()
                .unwrap_or(true)
        });
        let (encoding, mailmap) = if grep.is_some() {
            (
                rgit_porcelain::pretty::recode::output_encoding(&repo.config),
                (use_mailmap && ident_grep).then(|| repo.mailmap()),
            )
        } else {
            (Vec::new(), None)
        };
        Ok(Some(Filter {
            pathspec,
            trees: HashMap::new(),
            base: Vec::new(),
            tree_cache: rgit_porcelain::history::TreeCache::new(),
            grep,
            encoding,
            mailmap,
            bloom: None,
        }))
    }

    /// The walk read commit `id` with the root tree `tree`.
    pub(crate) fn note_tree(&mut self, id: &ObjectId, tree: ObjectId) {
        if self.pathspec.is_some() {
            self.trees.insert(*id, tree);
        }
    }

    fn tree(&mut self, repo: &Repository, id: &ObjectId) -> Result<ObjectId> {
        if let Some(tree) = self.trees.get(id) {
            return Ok(*tree);
        }
        let tree = repo.parse_commit(id)?.tree;
        self.trees.insert(*id, tree);
        Ok(tree)
    }

    /// Whether [`Filter::include`] matches the raw commit (text filters).
    pub(crate) fn wants_raw(&self) -> bool {
        self.grep.is_some()
    }

    /// The text filters pass commit `id`; `raw` is its content when the
    /// walk kept it (read here otherwise, after a commit-graph hit).
    pub(crate) fn include(
        &mut self,
        repo: &Repository,
        id: &ObjectId,
        raw: Option<&[u8]>,
    ) -> Result<bool> {
        let Some(grep) = &self.grep else {
            return Ok(true);
        };
        let read;
        let raw = match raw {
            Some(raw) => raw,
            None => {
                read = repo.read_kind(id, rgit_object::ObjectKind::Commit)?;
                &read
            }
        };
        // git matches the commit as it would show it: in the output
        // encoding, with the identities through the mailmap.
        let raw = rgit_porcelain::pretty::recode::for_grep(raw, &self.encoding);
        Ok(match &self.mailmap {
            Some(mm) => grep.matches(&mm.rewrite_object(rgit_object::ObjectKind::Commit, &raw)),
            None => grep.matches(&raw),
        })
    }

    /// `id` changes none of the paths compared with `parent` (the empty
    /// tree for `None`).
    pub(crate) fn treesame(
        &mut self,
        repo: &Repository,
        id: &ObjectId,
        parent: Option<&ObjectId>,
    ) -> Result<bool> {
        let Some(pathspec) = &self.pathspec else {
            return Ok(false);
        };
        // The commit-graph's filters answer "not changed" without reading
        // trees, for the first parent.
        let objects = repo.objects();
        let graph = objects.commit_graph();
        let bloom = self
            .bloom
            .get_or_insert_with(|| graph.and_then(|g| BloomFilter::new(g, pathspec)));
        let mut maybe = false;
        if let Some(b) = bloom {
            let mut diags = Vec::new();
            let answer = b.check(graph, id, parent, &mut diags);
            repo.push_diagnostics(diags.into_iter().map(bloom_diagnostic));
            match answer {
                BloomAnswer::DefinitelyNot => return Ok(true),
                BloomAnswer::Maybe => maybe = true,
                BloomAnswer::Unknown => {}
            }
        }
        let same = self.trees_same(repo, id, parent)?;
        if same && maybe {
            if let Some(Some(b)) = &mut self.bloom {
                b.false_positive(id);
            }
        }
        Ok(same)
    }

    fn trees_same(
        &mut self,
        repo: &Repository,
        id: &ObjectId,
        parent: Option<&ObjectId>,
    ) -> Result<bool> {
        let a = self.tree(repo, id)?;
        let b = match parent {
            Some(p) => Some(self.tree(repo, p)?),
            None => None,
        };
        if Some(a) == b {
            return Ok(true);
        }
        let Some(pathspec) = &self.pathspec else {
            return Ok(false);
        };
        let differ = self
            .tree_cache
            .differ(
                &repo.objects(),
                pathspec,
                Some(&a),
                b.as_ref(),
                &mut self.base,
            )
            .map_err(|tree| Error::corrupt_message(messages::bad_tree(&tree)))?;
        Ok(!differ)
    }
}

/// A problem of the commit-graph's filter data as a diagnostic.
pub(crate) fn bloom_diagnostic(d: rgit_commitgraph::Diag) -> crate::Diagnostic {
    crate::branch::diagnostic(match d {
        rgit_commitgraph::Diag::Error(m) => rgit_porcelain::Diagnostic::error(m),
        rgit_commitgraph::Diag::Warning(m) => rgit_porcelain::Diagnostic::warning(m),
    })
}

/// The error of a failed reachability question about `id`.
fn reach_error(e: revision::Error, id: &ObjectId) -> Error {
    match e {
        revision::Error::NotFound => Error::ObjectNotFound { id: *id },
        revision::Error::Fatal(message) => Error::corrupt_message(message),
        revision::Error::Lookup(e) => Error::corrupt_message(e.message()),
    }
}

/// The commit `id` names (a commit, or a tag pointing at one).
pub(crate) fn commit_of(resolver: &Resolver<'_>, id: &ObjectId) -> Result<ObjectId> {
    resolver.peel_to_commit(id).map_err(|e| match e {
        revision::Error::NotFound if resolver.repo().objects.kind(id).ok().flatten().is_some() => {
            Error::corrupt_message(messages::not_a(id, "commit"))
        }
        e => reach_error(e, id),
    })
}

/// Merge bases and reachability (`git merge-base`).
impl Repository {
    /// The best common ancestor of `a` and `b`, like `git merge-base a b`:
    /// `None` when they have no common history. Tags are peeled to their
    /// commits.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let main = repo.rev_parse("main")?;
    /// let topic = repo.rev_parse("topic")?;
    /// if let Some(base) = repo.merge_base(&main, &topic)? {
    ///     println!("topic forked from main at {base}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] for a missing commit, [`Error::Corrupt`]
    /// for an object that is not a commit or cannot be read.
    pub fn merge_base(&self, a: &ObjectId, b: &ObjectId) -> Result<Option<ObjectId>> {
        Ok(self
            .merge_bases(a, std::slice::from_ref(b))?
            .into_iter()
            .next())
    }

    /// All best common ancestors of `one` and a hypothetical merge of
    /// `others`, newest first, like `git merge-base --all one others...`.
    /// Criss-cross histories have more than one.
    ///
    /// # Errors
    /// As [`Repository::merge_base`].
    pub fn merge_bases(&self, one: &ObjectId, others: &[ObjectId]) -> Result<Vec<ObjectId>> {
        self.merge_bases_on(&self.odb, one, others)
    }

    /// [`Repository::merge_bases`] over the object database `odb`.
    pub(crate) fn merge_bases_on(
        &self,
        odb: &rgit_odb::ObjectDatabase,
        one: &ObjectId,
        others: &[ObjectId],
    ) -> Result<Vec<ObjectId>> {
        self.with_resolver_on(odb, |resolver| {
            let first = commit_of(resolver, one)?;
            let rest = others
                .iter()
                .map(|id| commit_of(resolver, id))
                .collect::<Result<Vec<_>>>()?;
            resolver
                .merge_bases_many(&first, &rest)
                .map_err(|e| reach_error(e, one))
        })
    }

    /// Whether `ancestor` is reachable from `descendant` (a commit is its
    /// own ancestor), like `git merge-base --is-ancestor`.
    ///
    /// # Errors
    /// As [`Repository::merge_base`].
    pub fn is_ancestor(&self, ancestor: &ObjectId, descendant: &ObjectId) -> Result<bool> {
        self.is_ancestor_on(&self.odb, ancestor, descendant)
    }

    /// [`Repository::is_ancestor`] over the object database `odb`.
    pub(crate) fn is_ancestor_on(
        &self,
        odb: &rgit_odb::ObjectDatabase,
        ancestor: &ObjectId,
        descendant: &ObjectId,
    ) -> Result<bool> {
        self.with_resolver_on(odb, |resolver| {
            let a = commit_of(resolver, ancestor)?;
            let d = commit_of(resolver, descendant)?;
            resolver
                .is_ancestor(&a, &d)
                .map_err(|e| reach_error(e, ancestor))
        })
    }
}

/// What [`Repository::describe`] looks for.
///
/// ```
/// let options = rgit::DescribeOptions::new().rev("main").tags(true).abbrev(10);
/// # let _ = options;
/// ```
#[derive(Debug, Clone)]
pub struct DescribeOptions {
    rev: Option<BString>,
    tags: bool,
    all: bool,
    long: bool,
    abbrev: Option<usize>,
    candidates: usize,
    first_parent: bool,
    patterns: Vec<String>,
    excludes: Vec<String>,
    always: bool,
    contains: bool,
    dirty: Option<BString>,
    broken: Option<BString>,
}

impl Default for DescribeOptions {
    fn default() -> Self {
        DescribeOptions::new()
    }
}

impl DescribeOptions {
    /// Describe `HEAD` by the nearest annotated tag (`git describe`).
    #[must_use]
    pub fn new() -> DescribeOptions {
        DescribeOptions {
            rev: None,
            tags: false,
            all: false,
            long: false,
            abbrev: None,
            candidates: 10,
            first_parent: false,
            patterns: Vec::new(),
            excludes: Vec::new(),
            always: false,
            contains: false,
            dirty: None,
            broken: None,
        }
    }

    /// The commit to describe (a revision expression; default `HEAD`).
    /// A blob is described as `<commit>:<path>`, the oldest commit
    /// reachable from `HEAD` whose tree holds it (`git describe <blob>`).
    #[must_use]
    pub fn rev(mut self, rev: impl AsRef<[u8]>) -> DescribeOptions {
        self.rev = Some(rev.as_ref().into());
        self
    }

    /// `--tags`: lightweight tags may describe too.
    #[must_use]
    pub fn tags(mut self, tags: bool) -> DescribeOptions {
        self.tags = tags;
        self
    }

    /// `--all`: every reference may describe (names get a `heads/`,
    /// `tags/` or `remotes/` prefix).
    #[must_use]
    pub fn all(mut self, all: bool) -> DescribeOptions {
        self.all = all;
        self
    }

    /// `--long`: always `<name>-<depth>-g<id>`, also on the named commit.
    #[must_use]
    pub fn long(mut self, long: bool) -> DescribeOptions {
        self.long = long;
        self
    }

    /// `--abbrev=<n>`: at least `n` hex digits of the object name (at
    /// least 4). `0` leaves the `-<depth>-g<id>` suffix out (and wins over
    /// [`DescribeOptions::long`]). Default: `core.abbrev`.
    #[must_use]
    pub fn abbrev(mut self, n: usize) -> DescribeOptions {
        self.abbrev = Some(if n == 0 { 0 } else { n.max(4) });
        self
    }

    /// `--candidates=<n>`: consider the `n` most recent names (default
    /// 10, at most 28); `0` is `--exact-match`.
    #[must_use]
    pub fn candidates(mut self, n: usize) -> DescribeOptions {
        self.candidates = n;
        self
    }

    /// `--first-parent`: follow only the first parent of merges.
    #[must_use]
    pub fn first_parent(mut self, first_parent: bool) -> DescribeOptions {
        self.first_parent = first_parent;
        self
    }

    /// `--match=<glob>`: only names matching one of the globs (without
    /// `refs/tags/`).
    #[must_use]
    pub fn matching(mut self, glob: impl Into<String>) -> DescribeOptions {
        self.patterns.push(glob.into());
        self
    }

    /// `--exclude=<glob>`: no name matching the glob.
    #[must_use]
    pub fn exclude(mut self, glob: impl Into<String>) -> DescribeOptions {
        self.excludes.push(glob.into());
        self
    }

    /// `--always`: the abbreviated object name when nothing describes the
    /// commit.
    #[must_use]
    pub fn always(mut self, always: bool) -> DescribeOptions {
        self.always = always;
        self
    }

    /// `--contains`: the first tag that comes after the commit instead of
    /// the last one before it, named like `git name-rev --tags
    /// --name-only` does (`v1.2~3`); with [`DescribeOptions::all`] any
    /// reference. [`DescribeOptions::matching`] and
    /// [`DescribeOptions::exclude`] select the tags,
    /// [`DescribeOptions::always`] falls back to the object name;
    /// the other settings do not apply.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let d = repo.describe(rgit::DescribeOptions::new().rev("HEAD~3").contains(true))?;
    /// println!("{d}"); // v1.3~1
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn contains(mut self, contains: bool) -> DescribeOptions {
        self.contains = contains;
        self
    }

    /// `--dirty[=<mark>]`: describe `HEAD` and append `mark` (git's default
    /// is `-dirty`) when the index or the work tree differs from it. The
    /// index file is refreshed first, as git does (see
    /// [`Repository::refresh_index`]). Cannot be combined with
    /// [`DescribeOptions::rev`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let d = repo.describe(rgit::DescribeOptions::new().tags(true).dirty("-dirty"))?;
    /// if d.mark.is_some() {
    ///     println!("{d} has local changes");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn dirty(mut self, mark: impl AsRef<[u8]>) -> DescribeOptions {
        self.dirty = Some(mark.as_ref().into());
        self
    }

    /// `--broken[=<mark>]`: like [`DescribeOptions::dirty`] (whose mark,
    /// default `-dirty`, still marks local changes), but a work tree that
    /// cannot be compared (an unreadable file, a damaged index, a failing
    /// filter) gets `mark` (git's default is `-broken`) instead of an
    /// error.
    #[must_use]
    pub fn broken(mut self, mark: impl AsRef<[u8]>) -> DescribeOptions {
        self.broken = Some(mark.as_ref().into());
        self
    }
}

/// The result of [`Repository::describe`]. Its `Display` is what
/// `git describe` prints: `v1.2`, `v1.2-3-gabc1234`, or the abbreviated
/// name with [`DescribeOptions::always`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Description {
    /// The described commit.
    pub commit: ObjectId,
    /// The name (`v1.2`; `tags/v1.2` with [`DescribeOptions::all`]);
    /// `None` when only the object name could be given. A byte string:
    /// reference names need not be UTF-8 (`.to_str()` gives a `&str`
    /// when they are).
    pub name: Option<BString>,
    /// Commits between the name and the commit (0: the commit is named).
    pub depth: usize,
    /// For a blob: its path in [`Description::commit`] (the text then
    /// ends with `:<path>`).
    pub path: Option<BString>,
    /// The mark of [`DescribeOptions::dirty`] or
    /// [`DescribeOptions::broken`] when the work tree is dirty or broken
    /// (the text ends with it).
    pub mark: Option<BString>,
    text: BString,
}

impl Description {
    /// What `git describe` prints, as raw bytes; `Display` shows the
    /// same with bytes that are not UTF-8 replaced by U+FFFD.
    #[must_use]
    pub fn as_bstr(&self) -> &BStr {
        self.text.as_bstr()
    }
}

impl std::fmt::Display for Description {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.text.as_bstr(), f)
    }
}

/// `git describe` for a commit.
impl Repository {
    /// The nearest tag (or other reference, see
    /// [`DescribeOptions::all`]) the commit can be described by, like
    /// `git describe`.
    ///
    /// A tag whose own name differs from its reference name adds the
    /// warning git prints to [`Repository::take_diagnostics`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let d = repo.describe(rgit::DescribeOptions::new().tags(true))?;
    /// println!("{d}"); // v1.2-3-gabc1234
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::NoName`] when nothing describes the commit (git's message);
    /// [`Error::RevisionNotFound`] or [`Error::Revision`] for the
    /// revision; [`Error::Corrupt`] for unreadable objects.
    pub fn describe(&self, options: DescribeOptions) -> Result<Description> {
        let marks = options.dirty.is_some() || options.broken.is_some();
        if marks && !options.contains && options.rev.is_some() {
            let option = if options.dirty.is_some() {
                "--dirty"
            } else {
                "--broken"
            };
            return Err(Error::InvalidArgument {
                argument: option.to_owned(),
                message: describe_msg::option_and_commitishes(option),
            });
        }
        let rev = options.rev.clone().unwrap_or_else(|| BString::from("HEAD"));
        let mut d = self.with_resolver(|resolver| {
            let text = &*crate::refs::backend_name(&rev);
            let id = resolver
                .resolve(text)
                .map_err(|e| Repository::revision_error(resolver, text, e))?;
            if options.contains {
                return self.describe_contains(resolver, &id, &options);
            }
            let objects = resolver.repo().objects;
            let commit = match resolver.peel_to_commit(&id) {
                Ok(c) => c,
                Err(_)
                    if objects.kind(&id).ok().flatten() == Some(rgit_object::ObjectKind::Blob) =>
                {
                    return self.describe_blob(resolver, &id, &options);
                }
                Err(_) if objects.kind(&id).ok().flatten().is_some() => {
                    return Err(Error::corrupt_message(
                        describe_msg::neither_commit_nor_blob(&rev.to_str_lossy()),
                    ));
                }
                Err(e) => return Err(reach_error(e, &id)),
            };
            self.describe_commit(resolver, commit, &options)
        })?;
        if marks && !options.contains {
            let mark = self.work_tree_mark(&options)?;
            if let Some(mark) = mark {
                d.text.extend_from_slice(&mark);
                d.mark = Some(mark);
            }
        }
        Ok(d)
    }

    /// `describe --dirty`/`--broken`: the mark to append, if any.
    fn work_tree_mark(&self, options: &DescribeOptions) -> Result<Option<BString>> {
        let dirty_mark = || {
            options
                .dirty
                .clone()
                .unwrap_or_else(|| BString::from("-dirty"))
        };
        // `git diff-index --quiet HEAD`: the work tree against `HEAD`.
        let check = || -> Result<bool> {
            self.refresh_index_gently()?;
            let tree = match self.head()?.id() {
                Some(id) => self.parse_commit(&id)?.tree,
                None => {
                    return Err(Error::RevisionNotFound {
                        spec: "HEAD".into(),
                    });
                }
            };
            Ok(!self
                .diff(crate::DiffOptions::tree_to_work_tree(tree))?
                .is_empty())
        };
        match (check(), &options.broken) {
            (Ok(false), _) => Ok(None),
            (Ok(true), _) => Ok(Some(dirty_mark())),
            (Err(_), Some(mark)) => Ok(Some(mark.clone())),
            (Err(e), None) => Err(e),
        }
    }

    /// `describe --contains`: the name `name-rev` gives the commit.
    fn describe_contains(
        &self,
        resolver: &Resolver<'_>,
        id: &ObjectId,
        options: &DescribeOptions,
    ) -> Result<Description> {
        let commit = commit_of(resolver, id)?;
        let kinds: &[&str] = if options.all {
            &["refs/heads/", "refs/remotes/", "refs/tags/"]
        } else {
            &["refs/tags/"]
        };
        let mut names = crate::NameRevOptions::new()
            .tags(!options.all)
            .name_only(true);
        for p in &options.patterns {
            for k in kinds {
                names = names.refs(format!("{k}{p}"));
            }
        }
        for p in &options.excludes {
            for k in kinds {
                names = names.exclude(format!("{k}{p}"));
            }
        }
        let name = self.name_revs(&[commit], &names)?.pop().flatten();
        let d = Describer {
            resolver,
            objects: resolver.repo().objects,
            options,
            commit,
        };
        match name {
            Some(name) => Ok(Description {
                commit,
                name: Some(name.clone()),
                depth: 0,
                path: None,
                mark: None,
                text: name,
            }),
            None if options.always => Ok(d.unnamed()),
            None => Err(Error::NoName {
                id: commit,
                message: describe_msg::cannot_describe(&commit.to_hex()),
            }),
        }
    }

    /// `describe <blob>`: the oldest commit reachable from `HEAD` holding
    /// the blob, described, with the blob's path.
    fn describe_blob(
        &self,
        resolver: &Resolver<'_>,
        blob: &ObjectId,
        options: &DescribeOptions,
    ) -> Result<Description> {
        let hex = blob.to_hex();
        let objects = resolver.repo().objects;
        let not_found = |message: String| Error::NoName { id: *blob, message };
        let head = self.head()?;
        let Some(head) = head.id() else {
            return Err(not_found(describe_msg::blob_unborn(&hex)));
        };
        let head = resolver
            .peel_to_commit(&head)
            .map_err(|_| not_found(describe_msg::blob_unreachable(&hex)))?;
        let (commit, path) = porcelain_describe::find_blob(objects, &head, blob)
            .map_err(|id| Error::corrupt_message(messages::bad_commit(&id)))?
            .ok_or_else(|| not_found(describe_msg::blob_unreachable(&hex)))?;
        let mut d = self.describe_commit(resolver, commit, options)?;
        d.text.push(b':');
        d.text.extend_from_slice(&path);
        d.path = Some(path.into());
        Ok(d)
    }

    /// The description of `commit` by the nearest name.
    fn describe_commit(
        &self,
        resolver: &Resolver<'_>,
        commit: ObjectId,
        options: &DescribeOptions,
    ) -> Result<Description> {
        let objects = resolver.repo().objects;
        let names = porcelain_describe::collect_names(
            objects,
            &self.refs,
            &Names {
                all: options.all,
                patterns: &options.patterns,
                excludes: &options.excludes,
            },
        )
        .map_err(Error::corrupt_message)?;
        let no_name = |message: String| Error::NoName {
            id: commit,
            message,
        };
        if names.is_empty() && !options.always {
            return Err(no_name(describe_msg::NO_NAMES.to_owned()));
        }
        let d = Describer {
            resolver,
            objects,
            options,
            commit,
        };
        let search = Search {
            tags: options.tags,
            all: options.all,
            first_parent: options.first_parent,
            candidates: options.candidates,
        };
        if let Some(n) = names.get(&commit)
            && search.usable(n)
        {
            return Ok(d.named(self, n, 0));
        }
        if options.candidates == 0 {
            return Err(no_name(describe_msg::no_exact_match(&commit.to_hex())));
        }
        if names.is_empty() {
            return Ok(d.unnamed());
        }
        let out = porcelain_describe::search(objects, &names, &commit, &search)
            .map_err(|id| Error::corrupt_message(messages::bad_commit(&id)))?;
        let Some(best) = out.candidates.first() else {
            if options.always {
                return Ok(d.unnamed());
            }
            let hex = commit.to_hex();
            return Err(no_name(if out.unusable_seen > 0 {
                describe_msg::no_annotated_tags(&hex)
            } else {
                describe_msg::no_tags(&hex)
            }));
        };
        Ok(d.named(self, &names[&best.commit], best.depth))
    }
}

/// Formats the result of one [`Repository::describe`].
struct Describer<'a, 'r> {
    resolver: &'a Resolver<'r>,
    objects: &'a dyn ObjectLookup,
    options: &'a DescribeOptions,
    commit: ObjectId,
}

impl Describer<'_, '_> {
    fn hex(&self) -> String {
        let id = &self.commit;
        let len = match self.options.abbrev {
            None => self.resolver.default_abbrev(),
            Some(0) => return id.to_hex(),
            Some(n) => n,
        };
        if len >= id.kind().hex_len() {
            return id.to_hex();
        }
        self.resolver
            .unique_abbrev(id, len)
            .unwrap_or_else(|_| id.to_hex_with_len(len))
    }

    fn unnamed(&self) -> Description {
        Description {
            commit: self.commit,
            name: None,
            depth: 0,
            path: None,
            mark: None,
            text: self.hex().into(),
        }
    }

    fn named(&self, repo: &Repository, n: &Name, depth: usize) -> Description {
        let (name, own) = porcelain_describe::display(self.objects, n, self.options.all);
        if let Some(own) = &own {
            let text = describe_msg::externally_known(&n.path, own);
            repo.push_diagnostics([Diagnostic::warning(rgit_bstr::lossy(&text))]);
        }
        let long =
            own.is_some() || (self.options.abbrev != Some(0) && (depth > 0 || self.options.long));
        // `name` is the backend's form: bytes that are not UTF-8 escaped.
        let text = if long {
            format!("{name}-{depth}-g{}", self.hex())
        } else {
            name.clone()
        };
        Description {
            commit: self.commit,
            name: Some(api_name_owned(name)),
            text: api_name_owned(text),
            depth,
            path: None,
            mark: None,
        }
    }
}

/// What [`Repository::blame`] computes.
///
/// ```
/// let options = rgit::BlameOptions::new().rev("v1.0").lines(10, 20).detect_moves(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct BlameOptions {
    rev: Option<BString>,
    lines: Option<(usize, usize)>,
    first_parent: bool,
    ignore_whitespace: bool,
    moves: bool,
    copies: u8,
    ignore_revs: Vec<ObjectId>,
    ignore_revs_files: Vec<std::path::PathBuf>,
    show_root: Option<bool>,
    final_version: FinalVersion,
    reverse: Option<BString>,
    since: Option<i64>,
    excludes: Vec<BString>,
    no_textconv: bool,
    cancel: Option<Cancel>,
}

/// Which version of the file [`Repository::blame`] blames.
#[derive(Debug, Clone, Default)]
enum FinalVersion {
    /// The commit of [`BlameOptions::rev`].
    #[default]
    Commit,
    /// The work tree file, on top of the commit.
    WorkTree,
    /// Given contents, on top of the commit.
    Contents(Vec<u8>),
}

impl BlameOptions {
    /// Blame the file as it is in `HEAD`, every line.
    #[must_use]
    pub fn new() -> BlameOptions {
        BlameOptions::default()
    }

    /// The commit whose version of the file is blamed (a revision
    /// expression; default `HEAD`). With [`BlameOptions::work_tree`] or
    /// [`BlameOptions::contents`] the commit the uncommitted version is
    /// compared with; with [`BlameOptions::reverse`] the end of the
    /// range.
    #[must_use]
    pub fn rev(mut self, rev: impl AsRef<[u8]>) -> BlameOptions {
        self.rev = Some(rev.as_ref().into());
        self
    }

    /// `-L <start>,<end>`: only lines `start` to `end` (1-based,
    /// inclusive; an `end` past the file means its last line).
    #[must_use]
    pub fn lines(mut self, start: usize, end: usize) -> BlameOptions {
        self.lines = Some((start, end));
        self
    }

    /// `--first-parent`: follow only the first parent of merges.
    #[must_use]
    pub fn first_parent(mut self, first_parent: bool) -> BlameOptions {
        self.first_parent = first_parent;
        self
    }

    /// `-w`: ignore whitespace when comparing versions.
    #[must_use]
    pub fn ignore_whitespace(mut self, ignore: bool) -> BlameOptions {
        self.ignore_whitespace = ignore;
        self
    }

    /// `-M`: find lines moved within the file.
    #[must_use]
    pub fn detect_moves(mut self, moves: bool) -> BlameOptions {
        self.moves = moves;
        self
    }

    /// `-C` given `level` times (0 to 3): find lines copied from other
    /// files of the same commit (1), of the commit that created the file
    /// (2), of any commit (3). Implies [`BlameOptions::detect_moves`].
    #[must_use]
    pub fn detect_copies(mut self, level: u8) -> BlameOptions {
        self.copies = level.min(3);
        self
    }

    /// `--ignore-rev`: pass the lines `commit` changed on to its parent
    /// where they can be matched.
    #[must_use]
    pub fn ignore_rev(mut self, commit: ObjectId) -> BlameOptions {
        self.ignore_revs.push(commit);
        self
    }

    /// `--root`: blame lines on root commits instead of treating them as
    /// boundaries. Default: `blame.showRoot`.
    #[must_use]
    pub fn show_root(mut self, show_root: bool) -> BlameOptions {
        self.show_root = Some(show_root);
        self
    }

    /// Blame the work tree version of the file, as `git blame <path>`
    /// does without a revision: lines that differ from the commit
    /// ([`BlameOptions::rev`], default `HEAD`, plus `MERGE_HEAD` during a
    /// merge) belong to a pseudo commit with the null object id
    /// ("Not Committed Yet"; see [`BlameHunk::is_uncommitted`]). The file
    /// is read in its repository form (as `git add` would store it).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let blame = repo.blame("src/lib.rs", rgit::BlameOptions::new().work_tree(true))?;
    /// let mine = blame.hunks().iter().filter(|h| h.is_uncommitted()).count();
    /// println!("{mine} uncommitted hunks");
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn work_tree(mut self, work_tree: bool) -> BlameOptions {
        self.final_version = if work_tree {
            FinalVersion::WorkTree
        } else {
            FinalVersion::Commit
        };
        self
    }

    /// `--contents`: blame `data` as if it were the file on top of the
    /// commit ([`BlameOptions::rev`], default `HEAD`); its own lines
    /// belong to the null object id, as with [`BlameOptions::work_tree`].
    #[must_use]
    pub fn contents(mut self, data: impl Into<Vec<u8>>) -> BlameOptions {
        self.final_version = FinalVersion::Contents(data.into());
        self
    }

    /// `--reverse <start>..<rev>`: blame the version of `start` and walk
    /// forward towards [`BlameOptions::rev`] (default `HEAD`): each line
    /// gets the last commit in which it still existed. Cannot be combined
    /// with [`BlameOptions::work_tree`] or [`BlameOptions::contents`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let blame = repo.blame("README.md", rgit::BlameOptions::new().reverse("v1.0"))?;
    /// for hunk in blame.hunks() {
    ///     println!("lines {}+{} lived until {}", hunk.final_start, hunk.lines, hunk.commit);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn reverse(mut self, start: impl AsRef<[u8]>) -> BlameOptions {
        self.reverse = Some(start.as_ref().into());
        self
    }

    /// `--since=<date>`: commits older than `seconds` (since the epoch)
    /// are boundaries that take every line reaching them.
    #[must_use]
    pub fn since(mut self, seconds: i64) -> BlameOptions {
        self.since = Some(seconds);
        self
    }

    /// `^<rev>` (or `<rev>..` before [`BlameOptions::rev`]): the commits
    /// reachable from `rev` are boundaries.
    #[must_use]
    pub fn exclude(mut self, rev: impl AsRef<[u8]>) -> BlameOptions {
        self.excludes.push(rev.as_ref().into());
        self
    }

    /// `--ignore-revs-file`: ignore the commits listed in `path` (full
    /// object names, one per line, `#` comments), after those of the
    /// files of `blame.ignoreRevsFile`; an empty path forgets the files
    /// named before it (also those of the configuration).
    #[must_use]
    pub fn ignore_revs_file(mut self, path: impl Into<std::path::PathBuf>) -> BlameOptions {
        self.ignore_revs_files.push(path.into());
        self
    }

    /// `--[no-]textconv`: run each version of the file through the
    /// textconv filter of its `diff=<driver>` attribute
    /// (`diff.<driver>.textconv`) before comparing. On by default, as for
    /// `git blame`.
    #[must_use]
    pub fn textconv(mut self, textconv: bool) -> BlameOptions {
        self.no_textconv = !textconv;
        self
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled (checked
    /// before the computation starts).
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> BlameOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// Consecutive lines of the blamed file that come from the same commit.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlameHunk {
    /// The commit that last changed the lines.
    pub commit: ObjectId,
    /// First line in the blamed version (1-based).
    pub final_start: usize,
    /// First line in the commit's version of the file (1-based).
    pub orig_start: usize,
    /// Number of lines.
    pub lines: usize,
    /// The path of the file in that commit (differs after a rename or
    /// with [`BlameOptions::detect_copies`]).
    pub orig_path: BString,
    /// The commit is a boundary (a root commit without
    /// [`BlameOptions::show_root`]): the lines may be older. `git blame`
    /// marks such lines with `^`.
    pub boundary: bool,
    /// The lines passed through a commit of
    /// [`BlameOptions::ignore_rev`].
    pub ignored: bool,
    /// The lines stayed with a commit of [`BlameOptions::ignore_rev`]
    /// because no older line matched.
    pub unblamable: bool,
}

impl BlameHunk {
    /// The lines are not committed: they come from the work tree
    /// ([`BlameOptions::work_tree`]) or the given contents
    /// ([`BlameOptions::contents`]); [`BlameHunk::commit`] is the null
    /// object id.
    #[must_use]
    pub fn is_uncommitted(&self) -> bool {
        self.commit.is_null()
    }
}

/// One line of a [`Blame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlameLine<'a> {
    /// Line number in the blamed version (1-based).
    pub line: usize,
    /// Line number in the commit's version (1-based).
    pub orig_line: usize,
    /// The hunk the line belongs to.
    pub hunk: &'a BlameHunk,
    /// The text, with its newline.
    pub text: &'a BStr,
}

/// The result of [`Repository::blame`]: which commit last changed each
/// line.
#[derive(Debug, Clone)]
pub struct Blame {
    hunks: Vec<BlameHunk>,
    content: Vec<u8>,
}

impl Blame {
    /// The hunks in line order.
    #[must_use]
    pub fn hunks(&self) -> &[BlameHunk] {
        &self.hunks
    }

    /// The blamed version of the file.
    #[must_use]
    pub fn content(&self) -> &BStr {
        self.content.as_bstr()
    }

    /// The blamed lines in order (only those of [`BlameOptions::lines`]).
    pub fn lines(&self) -> impl Iterator<Item = BlameLine<'_>> {
        let mut h = 0;
        self.content
            .lines_with_terminator()
            .enumerate()
            .filter_map(move |(i, text)| {
                while self
                    .hunks
                    .get(h)
                    .is_some_and(|hunk| hunk.final_start - 1 + hunk.lines <= i)
                {
                    h += 1;
                }
                let hunk = self.hunks.get(h)?;
                let first = hunk.final_start - 1;
                (i >= first).then(|| BlameLine {
                    line: i + 1,
                    orig_line: hunk.orig_start + (i - first),
                    hunk,
                    text: text.as_bstr(),
                })
            })
    }
}

/// `git blame` of a committed file.
impl Repository {
    /// Which commit last changed each line of `path` (relative to the top
    /// of the work tree) in the version of [`BlameOptions::rev`], like
    /// `git blame <rev> -- <path>`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let blame = repo.blame("src/lib.rs", rgit::BlameOptions::new())?;
    /// for line in blame.lines() {
    ///     print!("{:.8} {:4} {}", line.hunk.commit, line.line, line.text);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// The final version can also be the work tree
    /// ([`BlameOptions::work_tree`]) or given contents
    /// ([`BlameOptions::contents`]); [`BlameOptions::reverse`] walks
    /// forward instead. The commits of `blame.ignoreRevsFile` are ignored
    /// like those of [`BlameOptions::ignore_rev`].
    ///
    /// # Errors
    /// [`Error::PathNotFound`] when the commit (or for the work tree, the
    /// index and `HEAD`) has no such file,
    /// [`Error::InvalidArgument`] for a line range outside the file, an
    /// unreadable ignore-revs file or one with a line that is not an
    /// object name, and for [`BlameOptions::reverse`] combined with the
    /// work tree or contents or with the same start and end;
    /// [`Error::Io`] when the work tree file cannot be read; the errors of
    /// [`Repository::rev_parse`], [`Error::ObjectNotFound`] for missing
    /// objects, [`Error::Cancelled`].
    pub fn blame(&self, path: impl AsRef<[u8]>, options: BlameOptions) -> Result<Blame> {
        let path = path.as_ref();
        let rev = options.rev.clone().unwrap_or_else(|| BString::from("HEAD"));
        let commit = |rev: &BStr| {
            self.with_resolver(|resolver| {
                let text = &*crate::refs::backend_name(rev);
                let id = resolver
                    .resolve(text)
                    .map_err(|e| Repository::revision_error(resolver, text, e))?;
                commit_of(resolver, &id)
            })
        };
        let id = commit(rev.as_bstr())?;
        let start = match &options.reverse {
            Some(start) => {
                if !matches!(options.final_version, FinalVersion::Commit) {
                    return Err(Error::InvalidArgument {
                        argument: "--reverse".to_owned(),
                        message: blame_msg::CONTENTS_AND_REVERSE.to_owned(),
                    });
                }
                let s = commit(start.as_bstr())?;
                if s == id {
                    return Err(Error::InvalidArgument {
                        argument: "--reverse".to_owned(),
                        message: blame_msg::more_than_one_to_dig(
                            &start.to_str_lossy(),
                            &rev.to_str_lossy(),
                        ),
                    });
                }
                Some((start, s))
            }
            None => None,
        };
        let excludes = options
            .excludes
            .iter()
            .map(|r| commit(r.as_bstr()))
            .collect::<Result<Vec<_>>>()?;
        if let Some(cancel) = &options.cancel {
            cancel.check()?;
        }
        let settings = self.blame_settings(&options)?;
        let mut sb = Scoreboard::new(
            &self.odb,
            self.object_format(),
            &self.setup.common_dir,
            settings,
        );
        let missing = |e: rgit_porcelain::blame::Error| match e {
            rgit_porcelain::blame::Error::Missing(id) => Error::ObjectNotFound { id },
        };
        let shown = path.to_str_lossy();
        if !options.no_textconv {
            let checker = std::cell::RefCell::new(
                self.attribute_checker(["diff"], crate::AttributeSource::WorkTree)?,
            );
            let top = self.work_dir().map(std::path::Path::to_path_buf);
            let config = &self.config;
            sb.textconv = Some(rgit_porcelain::blame::textconv_filter(
                move |p: &[u8]| {
                    // A symbolic link in the work tree shows its target.
                    let link = top.as_ref().is_some_and(|w| {
                        std::fs::symlink_metadata(w.join(&*p.to_os_str_lossy()))
                            .is_ok_and(|m| m.file_type().is_symlink())
                    });
                    if link {
                        return None;
                    }
                    let mut checker = checker.borrow_mut();
                    let rgit_attr::State::Value(v) = checker.first_state(p) else {
                        return None;
                    };
                    let name = String::from_utf8_lossy(v).into_owned();
                    rgit_porcelain::diff::driver::load(config, &name)
                        .ok()?
                        .textconv
                },
                self.temp_dir(),
                self.repo.child_env.clone(),
            ));
        }
        let not_found = |message: String| Error::PathNotFound {
            path: path.into(),
            message,
        };
        let origin = match (&start, options.final_version) {
            (Some((name, start)), _) => {
                let children = rgit_porcelain::blame::children_towards(
                    &self.repo,
                    start,
                    &id,
                    options.first_parent,
                );
                sb.reverse(children);
                let n = sb.commit(start).map_err(missing)?;
                sb.reverse_start = Some(n);
                sb.final_origin(n, path).map_err(missing)?.ok_or_else(|| {
                    not_found(blame_msg::no_such_path_in(&shown, &name.to_str_lossy()))
                })?
            }
            (None, FinalVersion::Commit) => {
                let n = sb.commit(&id).map_err(missing)?;
                sb.final_origin(n, path).map_err(missing)?.ok_or_else(|| {
                    not_found(blame_msg::no_such_path_in(&shown, &rev.to_str_lossy()))
                })?
            }
            (None, version) => {
                let contents = match version {
                    FinalVersion::Contents(data) => Some(data),
                    _ => None,
                };
                let index = self.read_index().ok();
                let now = rgit_date::DateContext::from_vars(|name| self.env.var(name)).now;
                let (_, origin) = rgit_porcelain::blame::work_tree_origin(
                    &mut sb,
                    &self.repo,
                    index.as_ref(),
                    path,
                    vec![id],
                    contents,
                    || self.blame_work_tree_file(path),
                    now,
                )
                .map_err(|e| match e {
                    WorkTreeError::NoSuchPath => not_found(blame_msg::no_such_path_in_head(&shown)),
                    WorkTreeError::Missing(id) => Error::ObjectNotFound { id },
                    WorkTreeError::Read(e) => e,
                })?;
                origin
            }
        };
        for id in &excludes {
            sb.exclude(id).map_err(missing)?;
        }
        let final_blob = sb.content(origin).map_err(missing)?;
        let len = final_blob.len();
        let range = match options.lines {
            None => (0, len),
            Some((start, end)) => {
                if start == 0 || end < start || (start > len && len > 0) {
                    return Err(Error::InvalidArgument {
                        argument: format!("{start},{end}"),
                        message: blame_msg::only_lines(&shown, len),
                    });
                }
                (start - 1, end.min(len))
            }
        };
        sb.start(origin, final_blob, &[range]);
        sb.run().map_err(missing)?;
        let done = std::mem::take(&mut sb.done);
        let hunks = rgit_porcelain::blame::coalesce(done)
            .into_iter()
            .map(|e| {
                let origin = &sb.origins[e.suspect];
                let node = &sb.nodes[origin.commit];
                BlameHunk {
                    commit: node.id,
                    final_start: e.lno + 1,
                    orig_start: e.s_lno + 1,
                    lines: e.num,
                    orig_path: origin.path.as_slice().into(),
                    boundary: node.boundary,
                    ignored: e.ignored,
                    unblamable: e.unblamable,
                }
            })
            .collect();
        let content = sb.content(origin).map_err(missing)?.data.clone();
        Ok(Blame { hunks, content })
    }

    /// The work tree file `path` in blob form, for
    /// [`BlameOptions::work_tree`].
    fn blame_work_tree_file(&self, path: &[u8]) -> Result<Vec<u8>> {
        let top = self.require_work_dir()?;
        let full = top.join(&*path.to_os_str_lossy());
        let meta = full.symlink_metadata().map_err(|e| Error::io(&full, e))?;
        if meta.file_type().is_symlink() {
            return rgit_fs::read_link_bytes(&full).map_err(|e| Error::io(&full, e));
        }
        let data = std::fs::read(&full).map_err(|e| Error::io(&full, e))?;
        self.convert_to_git(path, data)
    }

    /// The settings of the blame computation: the options and the diff
    /// configuration (`diff.algorithm`, `diff.indentHeuristic`,
    /// `blame.showRoot`).
    fn blame_settings(&self, options: &BlameOptions) -> Result<Settings> {
        let mut diff = rgit_diff::DiffOptions::default();
        let config_bool = |key: &str| self.config.bool(key).ok().flatten();
        if let Some(name) = self.config.string("diff.algorithm").ok().flatten()
            && let Some((algorithm, minimal)) = rgit_diff::Algorithm::parse(&name.to_string())
        {
            diff.algorithm = algorithm;
            diff.minimal = minimal;
        }
        if let Some(h) = config_bool("diff.indentheuristic") {
            diff.indent_heuristic = h;
        }
        let mut ignore: HashSet<ObjectId> = HashSet::new();
        let files =
            rgit_porcelain::blame::ignore_revs_files(&self.config, self.work_dir(), &[] as &[&str]);
        let files = if options.ignore_revs_files.is_empty() {
            files
        } else {
            let mut all = files;
            for f in &options.ignore_revs_files {
                if f.as_os_str().is_empty() {
                    all.clear();
                } else {
                    all.push(f.clone());
                }
            }
            all
        };
        rgit_porcelain::blame::read_ignore_revs(&files, self.object_format(), &mut ignore)
            .map_err(|e| Error::InvalidArgument {
                argument: match &e {
                    IgnoreRevsError::CannotOpen(p) => p.to_string_lossy().into_owned(),
                    IgnoreRevsError::InvalidName(l) => String::from_utf8_lossy(l).into_owned(),
                },
                message: e.to_string(),
            })?;
        ignore.extend(options.ignore_revs.iter().copied());
        Ok(Settings {
            first_parent: options.first_parent,
            show_root: options
                .show_root
                .unwrap_or_else(|| config_bool("blame.showroot").unwrap_or(false)),
            since: options.since,
            diff,
            ignore_whitespace: options.ignore_whitespace,
            moves: (options.moves || options.copies > 0).then_some(20),
            copies: options.copies,
            copy_score: 40,
            ignore,
        })
    }
}

// The code of the guide is compiled with the doc tests.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/library/history.md")]
struct HistoryGuide;
