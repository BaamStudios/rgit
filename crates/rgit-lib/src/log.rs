// SPDX-License-Identifier: MIT
//! History: [`Repository::log`] walks commits like `git rev-list` and
//! hands out each one parsed.

use std::collections::HashMap;

use bstr::{BStr, BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_porcelain::revision::History;
use rgit_revwalk::revision::{Flags, Resolver};
use rgit_revwalk::walk::{self, CommitSource, Walk, WalkOptions};

use crate::{Cancel, Error, Repository, Result, messages};

// The code of the revisions guide is compiled with the doc tests.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/library/revisions.md")]
struct RevisionsGuide;

/// The order commits come out of a [`Log`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Order {
    /// Newest first by committer date (`git log` without options).
    #[default]
    CommitDate,
    /// No parent before all of its children, otherwise by committer date
    /// (`--date-order`).
    DateTopological,
    /// No parent before all of its children, lines of history kept
    /// together (`--topo-order`).
    Topological,
}

/// Which commits [`Repository::log`] visits.
///
/// ```
/// let options = rgit::LogOptions::new()
///     .rev("main")
///     .rev("^v1.0")
///     .first_parent(true)
///     .max_count(20);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct LogOptions {
    pub(crate) revs: Vec<BString>,
    order: Order,
    reverse: bool,
    first_parent: bool,
    max_count: Option<usize>,
    skip: usize,
    cancel: Option<Cancel>,
    /// Path limiting and text filters ([`crate::history`]).
    pub(crate) history: crate::history::LogFilters,
    /// `--parents` with paths: the parents of each commit are the
    /// commits of the walk they lead to (bisect).
    pub(crate) rewrite_parents: bool,
}

impl LogOptions {
    /// The history of `HEAD`, newest first.
    #[must_use]
    pub fn new() -> LogOptions {
        LogOptions::default()
    }

    /// Add a revision argument as `git log` takes them: a revision to
    /// start from (`main`, `v1.0`, an object name), `^<rev>` to leave out
    /// a commit and its ancestors, or a range (`v1.0..main`, `a...b`).
    /// Without any, the walk starts at `HEAD`.
    #[must_use]
    pub fn rev(mut self, rev: impl AsRef<[u8]>) -> LogOptions {
        self.revs.push(rev.as_ref().into());
        self
    }

    /// The order of the result.
    #[must_use]
    pub fn order(mut self, order: Order) -> LogOptions {
        self.order = order;
        self
    }

    /// Oldest first instead of newest first (applied after
    /// [`LogOptions::max_count`], like `git log --reverse`).
    #[must_use]
    pub fn reverse(mut self, reverse: bool) -> LogOptions {
        self.reverse = reverse;
        self
    }

    /// Follow only the first parent of merges (`--first-parent`).
    #[must_use]
    pub fn first_parent(mut self, first_parent: bool) -> LogOptions {
        self.first_parent = first_parent;
        self
    }

    /// Stop after `n` commits (`-n <n>`).
    #[must_use]
    pub fn max_count(mut self, n: usize) -> LogOptions {
        self.max_count = Some(n);
        self
    }

    /// Leave out the first `n` commits (`--skip=<n>`).
    #[must_use]
    pub fn skip(mut self, n: usize) -> LogOptions {
        self.skip = n;
        self
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled.
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> LogOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// When and in which time zone something happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Time {
    /// Seconds since the Unix epoch.
    pub seconds: i64,
    /// Offset of the author's time zone from UTC in minutes, east
    /// positive.
    pub offset_minutes: i32,
}

/// The author or the committer of a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    /// The name. A byte string: old commits are not always UTF-8 (see
    /// [`Commit::encoding`]).
    pub name: BString,
    /// The e-mail address, without the angle brackets.
    pub email: BString,
    /// The time; `None` if the commit has no well-formed date.
    pub time: Option<Time>,
}

impl Signature {
    pub(crate) fn parse(raw: Option<rgit_object::SignatureRef<'_>>) -> Signature {
        match raw {
            Some(s) => Signature {
                name: s.name.into(),
                email: s.email.into(),
                time: s.time().map(|t| Time {
                    seconds: t.seconds,
                    offset_minutes: t.offset_minutes,
                }),
            },
            None => Signature {
                name: BString::default(),
                email: BString::default(),
                time: None,
            },
        }
    }
}

/// A commit as [`Log`] hands it out.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Commit {
    /// The name of the commit.
    pub id: ObjectId,
    /// The tree of the commit.
    pub tree: ObjectId,
    /// The parents, first parent first, as the history has them: as
    /// recorded in the commit, unless the graft file gives others or the
    /// commit is a shallow boundary (no parents), like `git log`.
    pub parents: Vec<ObjectId>,
    /// Who wrote the change.
    pub author: Signature,
    /// Who made the commit.
    pub committer: Signature,
    /// The `encoding` header: the character encoding of the message and
    /// the names when it is not UTF-8.
    pub encoding: Option<BString>,
    /// The message as stored, bytes after the header block.
    pub message: BString,
}

impl Commit {
    /// The first line of the message.
    #[must_use]
    pub fn summary(&self) -> &BStr {
        self.message.lines().next().unwrap_or_default().as_bstr()
    }
}

/// Commits the walk has read and not handed out yet, parsed: the walk
/// reads a commit when it reaches it from a child and hands it out a
/// little later, so each commit is read and parsed once. Two generations
/// of at most [`PENDING_MAX`] commits bound the memory (the topological
/// orders read the whole graph before the first commit comes out; what
/// falls out is read again).
#[derive(Default)]
struct Pending {
    cur: HashMap<ObjectId, Kept>,
    old: HashMap<ObjectId, Kept>,
}

/// A parsed commit and, while the text filters of the log need it, its
/// raw content.
type Kept = (rgit_object::Commit, Option<Vec<u8>>);

const PENDING_MAX: usize = 1024;

impl Pending {
    fn insert(&mut self, id: ObjectId, commit: rgit_object::Commit, raw: Option<Vec<u8>>) {
        if self.cur.len() >= PENDING_MAX {
            self.old = std::mem::take(&mut self.cur);
        }
        self.cur.insert(id, (commit, raw));
    }

    fn take(&mut self, id: &ObjectId) -> Option<rgit_object::Commit> {
        self.cur
            .remove(id)
            .or_else(|| self.old.remove(id))
            .map(|(c, _)| c)
    }

    /// The raw content of commit `id`, if it was kept.
    fn raw(&self, id: &ObjectId) -> Option<&[u8]> {
        self.cur
            .get(id)
            .or_else(|| self.old.get(id))
            .and_then(|(_, raw)| raw.as_deref())
    }
}

/// Reads commits for the walk: parents and time from the commit-graph
/// where it has them (no object is read), else from the commit, which is
/// kept for [`Log::next`]. Grafts and shallow boundaries change the
/// parents (the commit-graph is not used while they exist).
struct Source<'r> {
    repo: &'r Repository,
    history: &'r History,
    cancel: Option<Cancel>,
    filter: Option<crate::history::Filter>,
    pending: Pending,
}

impl Source<'_> {
    /// Read and parse commit `id`.
    fn read(&self, id: &ObjectId) -> Result<rgit_object::Commit> {
        Ok(self.read_raw(id)?.0)
    }

    /// Read and parse commit `id`, with its raw content.
    fn read_raw(&self, id: &ObjectId) -> Result<(rgit_object::Commit, Vec<u8>)> {
        let data = self.repo.read_kind(id, ObjectKind::Commit)?;
        let commit = rgit_object::Commit::parse(self.repo.object_format(), &data)
            .map_err(|_| Error::corrupt_message(messages::bad_commit(id)))?;
        Ok((commit, data))
    }

    /// The parents of `id` as the history sees them: none at a shallow
    /// boundary, the grafted ones for a commit of the graft file, else
    /// those of `commit`.
    fn parents(&self, id: &ObjectId, commit: &rgit_object::Commit) -> Result<Vec<ObjectId>> {
        if self.history.shallow().contains(id) {
            return Ok(Vec::new());
        }
        if let Some(grafted) = self.history.grafted_parents(id) {
            return Ok(grafted.to_vec());
        }
        commit
            .parents()
            .map_err(|_| Error::corrupt_message(messages::bad_commit(id)))
    }
}

impl CommitSource for Source<'_> {
    type Error = Error;

    fn load(&mut self, id: &ObjectId) -> Result<walk::CommitInfo> {
        if let Some(cancel) = &self.cancel {
            cancel.check()?;
        }
        match self.history.graph_commit(&self.repo.odb, id) {
            Ok(Some(c)) => {
                if let Some(filter) = &mut self.filter {
                    filter.note_tree(id, c.tree);
                }
                return Ok(walk::CommitInfo {
                    parents: c.parents,
                    time: c.time,
                });
            }
            Ok(None) => {}
            Err(e) => return Err(lookup_error(e)),
        }
        let (commit, data) = self.read_raw(id)?;
        if let Some(filter) = &mut self.filter {
            if let Ok(tree) = commit.tree() {
                filter.note_tree(id, tree);
            }
        }
        // The text filters match the raw commit: keep it until they ask.
        let raw = self
            .filter
            .as_ref()
            .is_some_and(crate::history::Filter::wants_raw)
            .then_some(data);
        let info = walk::CommitInfo {
            parents: self.parents(id, &commit)?,
            time: commit
                .committer()
                .and_then(|c| c.time())
                .map_or(0, |t| t.seconds),
        };
        self.pending.insert(*id, commit, raw);
        Ok(info)
    }

    fn include(&mut self, id: &ObjectId) -> Result<bool> {
        match &mut self.filter {
            Some(filter) => filter.include(self.repo, id, self.pending.raw(id)),
            None => Ok(true),
        }
    }

    fn treesame(&mut self, id: &ObjectId, parent: Option<&ObjectId>) -> Result<bool> {
        match &mut self.filter {
            Some(filter) => filter.treesame(self.repo, id, parent),
            None => Ok(false),
        }
    }
}

/// A failure of the commit-graph as an error of the facade.
pub(crate) fn lookup_error(e: rgit_revwalk::revision::LookupError) -> Error {
    Error::corrupt_message(e.fatal.unwrap_or_else(|| e.errors.join("\n")))
}

/// The commits of a [`Repository::log`], in order. An iterator of
/// `Result<Commit>`: after an error (a missing or damaged commit, a
/// cancelled walk) it ends.
pub struct Log<'r> {
    walk: Walk<Source<'r>>,
    failed: bool,
}

impl std::fmt::Debug for Log<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Log").finish_non_exhaustive()
    }
}

impl Iterator for Log<'_> {
    type Item = Result<Commit>;

    fn next(&mut self) -> Option<Result<Commit>> {
        if self.failed {
            return None;
        }
        let next = match self.walk.next_commit() {
            Ok(Some(id)) => self.commit(id),
            Ok(None) => return None,
            Err(e) => Err(e),
        };
        self.failed = next.is_err();
        Some(next)
    }
}

impl Log<'_> {
    /// Runs the walk to its end and gives its candidates as `rev-list
    /// --bisect` counts them (bisect).
    pub(crate) fn bisect_candidates(
        mut self,
        first_parent: bool,
    ) -> Result<Vec<rgit_revwalk::bisect::Candidate>> {
        let mut shown = Vec::new();
        while let Some(id) = self.walk.next_commit()? {
            shown.push(id);
        }
        Ok(rgit_revwalk::bisect::from_walk(
            &self.walk,
            &shown,
            first_parent,
            false,
        ))
    }

    /// Commit `id` for handing out: the one the walk read (when it did
    /// not come from the commit-graph), with the parents the walk used.
    fn commit(&mut self, id: ObjectId) -> Result<Commit> {
        let source = self.walk.source_mut();
        let parsed = match source.pending.take(&id) {
            Some(c) => c,
            None => source.read(&id)?,
        };
        let parents = match self.walk.parents(&id) {
            Some(p) => p.to_vec(),
            None => self.walk.source().parents(&id, &parsed)?,
        };
        let bad = |_| Error::corrupt_message(messages::bad_commit(&id));
        Ok(Commit {
            id,
            tree: parsed.tree().map_err(bad)?,
            parents,
            author: Signature::parse(parsed.author()),
            committer: Signature::parse(parsed.committer()),
            encoding: parsed.encoding().map(BString::from),
            message: parsed.message().into(),
        })
    }
}

/// The commit `id` with the content `data`.
pub(crate) fn commit_from_data(
    hash: rgit_hash::HashKind,
    id: &ObjectId,
    data: &[u8],
) -> Result<Commit> {
    let bad = |_| Error::corrupt_message(messages::bad_commit(id));
    let commit = rgit_object::Commit::parse(hash, data).map_err(bad)?;
    Ok(Commit {
        id: *id,
        tree: commit.tree().map_err(bad)?,
        parents: commit.parents().map_err(bad)?,
        author: Signature::parse(commit.author()),
        committer: Signature::parse(commit.committer()),
        encoding: commit.encoding().map(BString::from),
        message: commit.message().into(),
    })
}

impl Repository {
    /// Commit `id`, parsed.
    pub(crate) fn parse_commit(&self, id: &ObjectId) -> Result<Commit> {
        let data = self.read_kind(id, ObjectKind::Commit)?;
        commit_from_data(self.object_format(), id, &data)
    }

    /// Walk the history as `git log` does: from the revisions of
    /// `options` (or `HEAD`) back through the parents.
    ///
    /// The walk is lazy where the order allows it: with the default order
    /// and no excluded revisions, taking the first ten commits reads
    /// about ten commits.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for commit in repo.log(rgit::LogOptions::new().rev("v1.0..HEAD").max_count(10))? {
    ///     let commit = commit?;
    ///     println!("{:.7} {} <{}>", commit.id, commit.summary(), commit.author.email);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::RevisionNotFound`] or [`Error::Revision`] for a revision
    /// that does not name a commit; reading commits can fail later, see
    /// [`Log`].
    pub fn log(&self, options: LogOptions) -> Result<Log<'_>> {
        let mut walk_options = WalkOptions {
            order: match options.order {
                Order::CommitDate => walk::Order::Default,
                Order::DateTopological => walk::Order::Date,
                Order::Topological => walk::Order::Topo,
            },
            reverse: options.reverse,
            first_parent: options.first_parent,
            max_count: options.max_count,
            skip: options.skip,
            rewrite_parents: options.rewrite_parents,
            ..WalkOptions::default()
        };
        let filter = crate::history::Filter::new(self, options.history, &mut walk_options)?;
        let mut walk = Walk::new(
            Source {
                repo: self,
                history: self.repo.history(),
                cancel: options.cancel,
                filter,
                pending: Pending::default(),
            },
            walk_options,
        );
        let revs = if options.revs.is_empty() {
            vec![BString::from("HEAD")]
        } else {
            options.revs
        };
        for rev in &revs {
            for (id, exclude) in self.rev_argument(rev.as_bstr())? {
                walk.push(&id, exclude)?;
            }
        }
        Ok(Log {
            walk,
            failed: false,
        })
    }

    /// The commits a revision argument of `git log` stands for, each with
    /// whether it is excluded: `<rev>`, `^<rev>`, `A..B`, `A...B`.
    pub(crate) fn rev_argument(&self, rev: &BStr) -> Result<Vec<(ObjectId, bool)>> {
        let text = &*crate::refs::backend_name(rev);
        self.with_resolver(|resolver| {
            let fail = |e| Repository::revision_error(resolver, text, e);
            let commit =
                |resolver: &Resolver<'_>, id: &ObjectId| resolver.peel_to_commit(id).map_err(fail);
            if let Some(items) = resolver.try_range(text, Flags::default()).map_err(fail)? {
                return items
                    .iter()
                    .map(|item| Ok((commit(resolver, &item.oid)?, item.negated)))
                    .collect();
            }
            let (name, exclude) = match text.strip_prefix('^') {
                Some(rest) => (rest, true),
                None => (text, false),
            };
            let id = resolver.resolve(name).map_err(fail)?;
            Ok(vec![(commit(resolver, &id)?, exclude)])
        })
    }
}
