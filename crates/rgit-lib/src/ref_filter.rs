// SPDX-License-Identifier: MIT
//! References as text (ADR 0005, step 6, #728): the format language of
//! `git for-each-ref`, `git branch --format` and `git tag --format`
//! ([`Repository::for_each_ref`], [`Repository::format_reference`]), with
//! sorting (`--sort`, also `version:refname`), name patterns and the
//! filters `--points-at`, `--[no-]merged` and `--[no-]contains`.
//!
//! The text is made by the code the command line uses
//! (`rgit_porcelain::ref_filter`), so it is the same as `git for-each-ref
//! --format=<format>` prints. `%(describe)` is computed in-process with
//! [`Repository::describe`], `%(signature)` with the checks of
//! [`Repository::verify_commit`].

use std::vec;

use bstr::BString;
use rgit_config::ConfigSet;
use rgit_date::DateContext;
use rgit_hash::{HashKind, ObjectId};
use rgit_porcelain::ref_filter::{
    self as engine, Env, Filters, FormatError, ItemCache, Listed, RefFormat, RefHooks, RefItem,
    RepoParts, Select, Selection, SortKey, Which, messages as msg,
};
use rgit_porcelain::signature::{self as signing, Check, Settings};

use crate::refs::{api_name_owned, backend_name};
use crate::{DescribeOptions, Error, Repository, Result};

/// How the values of atoms are quoted (`--shell`, `--perl`, `--python`,
/// `--tcl`), so that the output can be evaluated as a script.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RefQuoting {
    /// As they are (the default).
    #[default]
    None,
    /// `--shell`: single-quoted for a POSIX shell.
    Shell,
    /// `--perl`: Perl string literals.
    Perl,
    /// `--python`: Python string literals.
    Python,
    /// `--tcl`: Tcl string literals.
    Tcl,
}

/// What [`Repository::for_each_ref`] lists and how (`git for-each-ref`
/// options). The default lists every reference below `refs/` in name order
/// with git's default format `%(objectname) %(objecttype)\t%(refname)`.
#[derive(Debug, Clone, Default)]
pub struct RefFilterOptions {
    format: Option<String>,
    patterns: Vec<String>,
    excludes: Vec<String>,
    sort: Vec<String>,
    ignore_case: bool,
    count: Option<usize>,
    points_at: Vec<BString>,
    reach: Vec<(Which, BString)>,
    quoting: RefQuoting,
    color: bool,
    omit_empty: bool,
    start_after: Option<String>,
    include_root_refs: bool,
    cancel: Option<crate::Cancel>,
}

impl RefFilterOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// The listing checks it again every 256 references and ends
    /// with the error.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::RefFilterOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cancel(mut self, cancel: crate::Cancel) -> RefFilterOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Every reference, git's default format, in name order.
    #[must_use]
    pub fn new() -> RefFilterOptions {
        RefFilterOptions::default()
    }

    /// `--format=<format>`: the format language of git-for-each-ref(1)
    /// (`%(refname:short)`, `%(objectname:short)`, `%(upstream:track)`,
    /// `%(if)...%(then)...%(else)...%(end)`, `%(align:...)`, ...). Checked
    /// when the listing starts.
    #[must_use]
    pub fn format(mut self, format: impl Into<String>) -> RefFilterOptions {
        self.format = Some(format.into());
        self
    }

    /// A pattern a listed reference must match (any of them): a prefix of
    /// the full name ending at a `/` (`refs/heads`), or a glob whose `*`
    /// does not cross a `/` (`refs/tags/v1.*`).
    #[must_use]
    pub fn pattern(mut self, pattern: impl Into<String>) -> RefFilterOptions {
        self.patterns.push(pattern.into());
        self
    }

    /// `--exclude=<pattern>`: references matching it are not listed.
    #[must_use]
    pub fn exclude(mut self, pattern: impl Into<String>) -> RefFilterOptions {
        self.excludes.push(pattern.into());
        self
    }

    /// `--sort=<key>`: `[-][version:]<atom>`. The last key given is the
    /// primary one, as on the command line; ties are broken by name.
    #[must_use]
    pub fn sort(mut self, key: impl Into<String>) -> RefFilterOptions {
        self.sort.push(key.into());
        self
    }

    /// `--ignore-case`: patterns match and names sort ignoring case.
    #[must_use]
    pub fn ignore_case(mut self, on: bool) -> RefFilterOptions {
        self.ignore_case = on;
        self
    }

    /// `--count=<n>`: at most `n` references (after sorting).
    #[must_use]
    pub fn count(mut self, n: usize) -> RefFilterOptions {
        self.count = Some(n);
        self
    }

    /// `--points-at=<object>`: only references that point to the object
    /// (directly or through annotated tags).
    #[must_use]
    pub fn points_at(mut self, rev: impl AsRef<[u8]>) -> RefFilterOptions {
        self.points_at.push(rev.as_ref().into());
        self
    }

    /// `--merged=<commit>`: only references whose commit `rev` reaches.
    #[must_use]
    pub fn merged(mut self, rev: impl AsRef<[u8]>) -> RefFilterOptions {
        self.reach.push((Which::Merged, rev.as_ref().into()));
        self
    }

    /// `--no-merged=<commit>`: only references whose commit `rev` does not
    /// reach.
    #[must_use]
    pub fn no_merged(mut self, rev: impl AsRef<[u8]>) -> RefFilterOptions {
        self.reach.push((Which::NoMerged, rev.as_ref().into()));
        self
    }

    /// `--contains=<commit>`: only references whose commit reaches `rev`.
    #[must_use]
    pub fn contains(mut self, rev: impl AsRef<[u8]>) -> RefFilterOptions {
        self.reach.push((Which::Contains, rev.as_ref().into()));
        self
    }

    /// `--no-contains=<commit>`: only references whose commit does not
    /// reach `rev`.
    #[must_use]
    pub fn no_contains(mut self, rev: impl AsRef<[u8]>) -> RefFilterOptions {
        self.reach.push((Which::NoContains, rev.as_ref().into()));
        self
    }

    /// `--shell`, `--perl`, `--python`, `--tcl`.
    #[must_use]
    pub fn quoting(mut self, quoting: RefQuoting) -> RefFilterOptions {
        self.quoting = quoting;
        self
    }

    /// `--color=always`: `%(color:...)` gives escape sequences (default:
    /// nothing).
    #[must_use]
    pub fn color(mut self, on: bool) -> RefFilterOptions {
        self.color = on;
        self
    }

    /// `--omit-empty`: references whose text is empty are skipped.
    #[must_use]
    pub fn omit_empty(mut self, on: bool) -> RefFilterOptions {
        self.omit_empty = on;
        self
    }

    /// `--start-after=<marker>`: only names after `marker` (not with
    /// patterns or sort keys).
    #[must_use]
    pub fn start_after(mut self, marker: impl AsRef<[u8]>) -> RefFilterOptions {
        self.start_after = Some(backend_name(marker.as_ref()).into_owned());
        self
    }

    /// `--include-root-refs`: also `HEAD` and the other root references.
    #[must_use]
    pub fn include_root_refs(mut self, on: bool) -> RefFilterOptions {
        self.include_root_refs = on;
        self
    }
}

/// One listed reference and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FormattedRef {
    /// The full name (`refs/heads/main`).
    pub name: BString,
    /// The object it points to.
    pub id: ObjectId,
    /// The target of a symbolic reference.
    pub symref: Option<BString>,
    /// The expanded format, without a line feed.
    pub text: BString,
}

/// The iterator of [`Repository::for_each_ref`].
///
/// When the references are wanted in name order (no sort key, or only
/// `refname`, and no `%(is-base)`), each one is read, filtered and
/// formatted as the iterator reaches it; otherwise the first call reads and
/// sorts them all. An error ends the iteration.
pub struct FormattedRefs<'r> {
    repo: &'r Repository,
    env: Env<'r, rgit_porcelain::Repo>,
    format: RefFormat,
    state: State<'r>,
    keys: Vec<SortKey>,
    ignore_case: bool,
    omit_empty: bool,
    left: usize,
    cancel: Option<crate::Cancel>,
    seen: u32,
}

enum State<'r> {
    Reading(Select<'r, rgit_porcelain::Repo>),
    Unsorted(Select<'r, rgit_porcelain::Repo>),
    Sorted(vec::IntoIter<(RefItem, ItemCache)>),
    Done,
}

impl std::fmt::Debug for FormattedRefs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FormattedRefs").finish_non_exhaustive()
    }
}

impl<'r> FormattedRefs<'r> {
    /// A broken reference the listing passes over: git warns.
    fn warn(&self, entry: Listed) -> Option<RefItem> {
        match entry {
            Listed::Ref(it) => Some(it),
            Listed::Broken(n) => {
                self.repo.push_diagnostics([crate::Diagnostic::warning(
                    rgit_refs::messages::ignoring_broken_ref(&n),
                )]);
                None
            }
            Listed::BadName(n) => {
                self.repo.push_diagnostics([crate::Diagnostic::warning(
                    rgit_refs::messages::ignoring_broken_name(&n),
                )]);
                None
            }
        }
    }

    fn sort_all(&mut self, select: Select<'r, rgit_porcelain::Repo>) -> Result<()> {
        let mut items = Vec::new();
        for entry in select {
            if let Some(it) = self.warn(entry.map_err(|e| self.repo.engine_error(e))?) {
                items.push(it);
            }
        }
        self.env
            .choose_bases(items.iter().map(|it| (it.name.as_str(), it.oid)));
        let suffixes = if self.keys.iter().any(|k| k.version) {
            engine::version_suffixes(&self.repo.config, &self.env.sink)
        } else {
            Vec::new()
        };
        let sorted = self
            .env
            .sort(items, &self.keys, self.ignore_case, &suffixes)
            .map_err(|e| self.repo.engine_error(e))?;
        self.state = State::Sorted(sorted.into_iter());
        Ok(())
    }

    /// The next reference to format.
    fn next_item(&mut self) -> Result<Option<(RefItem, ItemCache)>> {
        loop {
            match std::mem::replace(&mut self.state, State::Done) {
                State::Done => return Ok(None),
                State::Unsorted(select) => self.sort_all(select)?,
                State::Sorted(mut items) => {
                    let next = items.next();
                    self.state = State::Sorted(items);
                    return Ok(next);
                }
                State::Reading(mut select) => {
                    let Some(entry) = select.next() else {
                        return Ok(None);
                    };
                    let entry = entry.map_err(|e| self.repo.engine_error(e))?;
                    self.state = State::Reading(select);
                    if let Some(it) = self.warn(entry) {
                        return Ok(Some((it, ItemCache::default())));
                    }
                }
            }
        }
    }

    fn step(&mut self) -> Result<Option<FormattedRef>> {
        while self.left > 0 {
            let Some((it, cache)) = self.next_item()? else {
                return Ok(None);
            };
            self.left -= 1;
            let text = self
                .env
                .render(&self.format.pieces, &it, &cache, self.format.reset_at_eol)
                .map_err(|e| self.repo.engine_error(e))?;
            if self.omit_empty && text.is_empty() {
                continue;
            }
            return Ok(Some(FormattedRef {
                name: api_name_owned(it.name),
                id: it.oid,
                symref: it.symref.map(api_name_owned),
                text: text.into(),
            }));
        }
        Ok(None)
    }
}

impl Iterator for FormattedRefs<'_> {
    type Item = Result<FormattedRef>;

    fn next(&mut self) -> Option<Result<FormattedRef>> {
        // A coarse check: every 256 references.
        self.seen = self.seen.wrapping_add(1);
        if self.seen % 256 == 0
            && let Err(e) = crate::cancel::check(self.cancel.as_ref())
        {
            self.state = State::Done;
            self.left = 0;
            return Some(Err(e));
        }
        match self.step() {
            Ok(r) => r.map(Ok),
            Err(e) => {
                self.state = State::Done;
                self.left = 0;
                Some(Err(e))
            }
        }
    }
}

/// Revisions, `%(describe)`, `%(signature)` and `$HOME` for the engine.
impl RefHooks for Repository {
    fn resolve(&self, name: &str) -> Option<ObjectId> {
        self.rev_parse(name).ok()
    }

    fn describe(
        &self,
        _store: &rgit_refs::files::FilesStore,
        id: &ObjectId,
        args: &[String],
    ) -> Vec<u8> {
        let mut o = DescribeOptions::new().rev(id.to_hex());
        for a in args {
            if a == "--tags" {
                o = o.tags(true);
            } else if let Some(n) = a.strip_prefix("--abbrev=") {
                o = o.abbrev(n.parse().unwrap_or(7));
            } else if let Some(g) = a.strip_prefix("--match=") {
                o = o.matching(g);
            } else if let Some(g) = a.strip_prefix("--exclude=") {
                o = o.exclude(g);
            }
        }
        match self.describe(o) {
            Ok(d) => d.as_bstr().to_vec(),
            Err(_) => Vec::new(),
        }
    }

    fn home_dir(&self) -> Option<std::path::PathBuf> {
        self.env.var("HOME").map(std::path::PathBuf::from)
    }

    fn verify_signature(
        &self,
        config: &ConfigSet,
        hash: HashKind,
        commit: &[u8],
    ) -> Option<rgit_porcelain::Result<Check>> {
        let mut settings = match Settings::from_config(config, &*self.env) {
            Ok(s) => s,
            Err(b) => return Some(Err(rgit_porcelain::Error::fatal(b.message))),
        };
        settings.program_dir = Some(self.work_dir().unwrap_or(self.git_dir()).to_path_buf());
        let Some((payload, signature)) = signing::commit_signature(hash, commit) else {
            return Some(Ok(Check::default()));
        };
        let dates = DateContext::from_vars(|name| self.env.var(name));
        let mut check = signing::check(&settings, &dates, &payload, &signature);
        self.push_diagnostics(
            std::mem::take(&mut check.diagnostics)
                .into_iter()
                .map(crate::branch::diagnostic),
        );
        Some(Ok(check))
    }
}

impl Repository {
    /// An error of the engine: its diagnostics become the repository's,
    /// the message an [`Error::Corrupt`].
    fn engine_error(&self, e: rgit_porcelain::Error) -> Error {
        let (kind, diagnostics) = e.into_parts();
        self.push_diagnostics(diagnostics.into_iter().map(crate::branch::diagnostic));
        Error::corrupt_message(rgit_porcelain::Error::new(kind).to_string())
    }

    /// A format error: [`Error::InvalidArgument`] naming `argument`.
    fn format_error(&self, argument: &str, e: FormatError) -> Error {
        self.push_diagnostics(e.diagnostics().into_iter().map(crate::branch::diagnostic));
        Error::InvalidArgument {
            argument: argument.to_owned(),
            message: e.message(),
        }
    }

    /// An evaluator over this repository.
    fn ref_env(&self) -> Env<'_, rgit_porcelain::Repo> {
        let mut env = Env::new(&self.repo, &self.refs);
        env.repo = Some(RepoParts {
            setup: &self.setup,
            config: &self.config,
            hooks: self,
        });
        env.sink = self.credential_sink();
        env.date_ctx = DateContext::from_vars(|name| self.env.var(name));
        env
    }

    /// The references of the repository as text, like `git for-each-ref`
    /// prints them: filtered, sorted and formatted as `options` say. See
    /// [`FormattedRefs`] for when the work is done.
    ///
    /// ```no_run
    /// use rgit::{RefFilterOptions, Repository};
    ///
    /// # fn main() -> rgit::Result<()> {
    /// let repo = Repository::open(".")?;
    /// let options = RefFilterOptions::new()
    ///     .pattern("refs/tags")
    ///     .sort("-version:refname")
    ///     .format("%(refname:short) %(objectname:short) %(contents:subject)");
    /// for tag in repo.for_each_ref(&options)? {
    ///     println!("{}", tag?.text);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] for a format or sort key that does not
    /// parse, for `%(rest)`, for a `%(ahead-behind:...)`/`%(is-base:...)`
    /// revision that is not a commit, and for a filter revision that is
    /// not a commit; [`Error::RevisionNotFound`] (and the other errors of
    /// [`Repository::rev_parse`]) for a filter revision that does not
    /// resolve; [`Error::Corrupt`] while iterating when the references
    /// cannot be read or an object a format needs is missing. Broken
    /// references are skipped with a warning
    /// ([`Repository::take_diagnostics`]).
    pub fn for_each_ref<'r>(&'r self, options: &'r RefFilterOptions) -> Result<FormattedRefs<'r>> {
        crate::cancel::check(options.cancel.as_ref())?;
        let fmt_text = options
            .format
            .as_deref()
            .unwrap_or(crate::messages::FOR_EACH_REF_FORMAT);
        let format = RefFormat::parse(fmt_text).map_err(|e| self.format_error(fmt_text, e))?;
        if format.has_rest() {
            return Err(Error::InvalidArgument {
                argument: fmt_text.to_owned(),
                message: msg::rejected_atom("rest"),
            });
        }
        let quote = match options.quoting {
            RefQuoting::None => engine::Quote::None,
            RefQuoting::Shell => engine::Quote::Shell,
            RefQuoting::Perl => engine::Quote::Perl,
            RefQuoting::Python => engine::Quote::Python,
            RefQuoting::Tcl => engine::Quote::Tcl,
        };
        if format.has_raw()
            && matches!(
                quote,
                engine::Quote::Shell | engine::Quote::Python | engine::Quote::Tcl
            )
        {
            return Err(Error::InvalidArgument {
                argument: fmt_text.to_owned(),
                message: msg::RAW_QUOTED.to_owned(),
            });
        }
        let keys = if options.sort.is_empty() {
            vec![SortKey::parse("refname").map_err(|e| self.format_error("refname", e))?]
        } else {
            engine::parse_sort_keys(&options.sort)
                .map_err(|e| self.format_error(&options.sort.join(" "), e))?
        };

        let mut filters = Filters::default();
        for p in &options.points_at {
            filters.points_at.push(self.rev_parse(p)?);
        }
        for (which, rev) in &options.reach {
            let id = self.rev_parse(rev)?;
            if filters.add(&self.repo, *which, id).is_err() {
                let name = backend_name(rev).into_owned();
                return Err(Error::InvalidArgument {
                    message: match which {
                        Which::Merged => msg::must_point_to_commit("merged"),
                        Which::NoMerged => msg::must_point_to_commit("no-merged"),
                        _ => msg::no_such_commit(&name),
                    },
                    argument: name,
                });
            }
        }

        let mut env = self.ref_env();
        env.quote = quote;
        env.color = options.color;
        env.prepare(format.atoms().chain(keys.iter().map(|k| &k.atom)))
            .map_err(|e| {
                let (kind, diagnostics) = e.into_parts();
                self.push_diagnostics(diagnostics.into_iter().map(crate::branch::diagnostic));
                Error::InvalidArgument {
                    argument: fmt_text.to_owned(),
                    message: rgit_porcelain::Error::new(kind).to_string(),
                }
            })?;
        let selection = Selection {
            patterns: &options.patterns,
            excludes: &options.excludes,
            ignore_case: options.ignore_case,
            start_after: options.start_after.as_deref(),
            include_root_refs: options.include_root_refs,
        };
        let select = Select::new(&self.refs, &self.repo, selection, filters)
            .map_err(|e| self.engine_error(e))?;
        let state = if engine::in_store_order(&keys, options.ignore_case, format.atoms()) {
            State::Reading(select)
        } else {
            State::Unsorted(select)
        };
        Ok(FormattedRefs {
            repo: self,
            env,
            format,
            state,
            keys,
            ignore_case: options.ignore_case,
            omit_empty: options.omit_empty,
            left: options.count.unwrap_or(usize::MAX),
            cancel: options.cancel.clone(),
            seen: 0,
        })
    }

    /// The reference with the full name `name` (`refs/heads/main`,
    /// `HEAD`) formatted with `format` (the language of
    /// [`RefFilterOptions::format`]), like `git for-each-ref
    /// --format=<format> <name>` prints it for that one reference.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let line = repo.format_reference("refs/heads/main", "%(refname:short) %(upstream:track)")?;
    /// println!("{line}");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ReferenceNotFound`] if there is no such reference (or it
    /// leads to no object), [`Error::InvalidRefName`] for a name that is
    /// not valid, [`Error::InvalidArgument`] for a format that does not
    /// parse, [`Error::Corrupt`] when an object the format needs is
    /// missing.
    pub fn format_reference(&self, name: impl AsRef<[u8]>, format: &str) -> Result<BString> {
        let name = name.as_ref();
        let reference = self.find_reference(name)?;
        let Some((reference, oid)) = reference.and_then(|r| r.id.map(|id| (r, id))) else {
            return Err(Error::ReferenceNotFound {
                name: name.into(),
                message: msg::no_such_ref(&backend_name(name)),
            });
        };
        let parsed = RefFormat::parse(format).map_err(|e| self.format_error(format, e))?;
        let mut env = self.ref_env();
        env.prepare(parsed.atoms())
            .map_err(|e| self.engine_error(e))?;
        let item = RefItem {
            name: backend_name(name).into_owned(),
            oid,
            symref: match reference.target {
                crate::Target::Symbolic(t) => Some(backend_name(&t).into_owned()),
                _ => None,
            },
        };
        let text = env
            .render(
                &parsed.pieces,
                &item,
                &ItemCache::default(),
                parsed.reset_at_eol,
            )
            .map_err(|e| self.engine_error(e))?;
        Ok(text.into())
    }
}

// The code of the guide is compiled with the doc tests.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/library/ref_filter.md")]
struct RefFilterGuide;
