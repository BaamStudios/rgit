// SPDX-License-Identifier: MIT
//! Shared by `rev-list` and `log`: the revision and walk options
//! (Documentation/rev-list-options.adoc), the starting points, the walk
//! over the repository's object database and the output.
//!
//! The walk itself (orderings, limiting, boundary, sides, objects) lives in
//! `rgit_revwalk::walk`; this module wires it to the repository and prints.

pub(crate) mod bitmap;
mod bundle_walk;
mod decorate;
mod follow;
pub mod graph;
pub use rgit_porcelain::pretty::layout;
mod line_log;
pub mod mailmap;
mod missing;
pub use missing::Patterns as SparseBlob;
mod options;
mod paths;
pub use rgit_porcelain::pretty;
pub(crate) use rgit_porcelain::pretty::recode;
mod reflog_walk;
pub(crate) mod tips;
use rgit_porcelain::pretty::userformat;

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};

use rgit_config::ConfigSet;
use rgit_date::DateContext;
use rgit_hash::ObjectId;
use rgit_object::{Commit, ObjectKind, TreeIter};
use rgit_repo::Setup;
use rgit_revwalk::bisect;
use rgit_revwalk::revision::{self, ObjectLookup, RefLookup, Resolver};
use rgit_revwalk::walk::grep::CommitGrep;
use rgit_revwalk::walk::objects::ObjectLister;
use rgit_revwalk::walk::{CommitInfo, CommitSource, Shown, Side, TraverseFailure, Walk};

use crate::messages::rev_list as msg;
use crate::repo::{self, Mode};
use crate::revisions::{self, Config, IndexFile, Objects, Refs, WorkTree};
use crate::signing::verify::{self, Check};
use crate::{Context, Die};
pub use bundle_walk::bundle_walk;
use decorate::{Colors, Decorations, Parts};
pub use options::Options;
use options::{Abbrev, Decorate, MergeDiff, MergesPatch, ObjectsMode};
use pretty::{Entry, Pretty, Style};
use userformat::{BadColor, Item, Lookup, Settings};

/// The delta base cache of `--objects` walks without
/// `core.deltaBaseCacheLimit`.
const OBJECTS_DELTA_BASE_CACHE_LIMIT: usize = 32 << 20;

/// The default `color.diff.commit`.
const YELLOW: &str = "\x1b[33m";
use tips::Resolved;

/// Which command parses the arguments (they differ in error handling and
/// defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    RevList,
    Log,
}

/// The repository as `rev-list` and `log` use it.
pub struct Repo<'a> {
    pub setup: &'a Setup,
    pub config: &'a ConfigSet,
    pub objects: &'a Objects,
    pub refs: &'a Refs,
    pub resolver: &'a Resolver<'a>,
}

impl Repo<'_> {
    /// Read and parse a commit.
    pub fn read_commit(&self, id: &ObjectId) -> Option<(Commit, std::rc::Rc<[u8]>)> {
        let (kind, data) = self.objects.read_shared(id).ok()??;
        if kind != ObjectKind::Commit {
            return None;
        }
        let commit = Commit::parse(self.objects.hash_kind(), &data).ok()?;
        Some((commit, data))
    }

    /// The parents the walk uses (none at a shallow boundary).
    pub fn parents(&self, id: &ObjectId, commit: &Commit) -> Vec<ObjectId> {
        self.walk_parents(id, || commit.parents().unwrap_or_default())
    }

    /// [`Repo::parents`] with the stored parents from `stored`.
    fn walk_parents(&self, id: &ObjectId, stored: impl FnOnce() -> Vec<ObjectId>) -> Vec<ObjectId> {
        if self.objects.is_shallow(id) {
            return Vec::new();
        }
        if let Some(grafted) = self.objects.grafted_parents(id) {
            return grafted;
        }
        stored()
    }

    /// `id` abbreviated to at least `len` digits, unique in the repository.
    fn abbrev(&self, id: &ObjectId, len: usize) -> String {
        if len >= id.kind().hex_len() {
            return id.to_hex();
        }
        self.resolver
            .unique_abbrev(id, len)
            .unwrap_or_else(|_| id.to_hex_with_len(len))
    }

    /// The revision a command without revisions starts at: `--default
    /// <rev>`, else `HEAD` for `log` (`None`: there is none). A default
    /// that names no object fails: a symbolic ref to an unborn branch
    /// names the branch, anything else is a broken current branch.
    pub fn default_revision(&self, cmd: Command, opts: &Options) -> Result<Option<String>, Die> {
        let rev = match (&opts.default_rev, cmd) {
            (Some(rev), _) => rev.clone(),
            (None, Command::Log) => "HEAD".to_string(),
            (None, Command::RevList) => return Ok(None),
        };
        let found = self.resolver.resolve(&rev).is_ok();
        // The lookup is done again when the tips are resolved.
        let _ = self.resolver.take_diagnostics();
        if found {
            return Ok(Some(rev));
        }
        if let Ok(Some(r)) = self.refs.resolve(&rev)
            && r.oid.is_none()
            && rgit_refs::name::is_valid_refname(
                r.name.as_bytes(),
                rgit_refs::name::RefNameFlags::default(),
            )
        {
            let branch = r.name.strip_prefix("refs/heads/").unwrap_or(&r.name);
            return Err(Die::Fatal(msg::unborn_branch(branch)));
        }
        Err(Die::Fatal(msg::BROKEN_CURRENT_BRANCH.to_string()))
    }

    /// `HEAD` of every other work tree of the repository (`--all` includes
    /// them).
    fn other_worktree_heads(&self) -> Vec<ObjectId> {
        let common = self.setup.common_dir.as_path();
        let mut dirs = vec![common.to_path_buf()];
        if let Ok(entries) = std::fs::read_dir(common.join("worktrees")) {
            let mut wt: Vec<_> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
            wt.sort();
            dirs.extend(wt);
        }
        let own = std::path::absolute(&self.setup.git_dir).ok();
        let mut out = Vec::new();
        for dir in dirs {
            if std::path::absolute(&dir).ok() == own {
                continue;
            }
            let Ok(text) = rgit_refs::read_head_text(&dir) else {
                continue;
            };
            let text = text.trim_end();
            let id = match text.strip_prefix("ref: ") {
                Some(name) => self.refs.resolve(name).ok().flatten().and_then(|r| r.oid),
                None => ObjectId::from_hex(self.objects.hash_kind(), text.as_bytes()).ok(),
            };
            out.extend(id);
        }
        out
    }

    /// The root tree of commit `id`.
    fn tree_of(&self, id: &ObjectId) -> Option<ObjectId> {
        let (kind, data) = self.objects.read_shared(id).ok()??;
        if kind != ObjectKind::Commit {
            return None;
        }
        Commit::tree_of_data(self.objects.hash_kind(), &data).ok()
    }
}

/// The walk's view of the repository, with the text filters.
struct Commits<'r, 'a> {
    repo: &'r Repo<'a>,
    grep: Option<CommitGrep>,
    /// The output encoding commits are converted to before the text
    /// filters see them.
    grep_encoding: Vec<u8>,
    /// Patch ids for `--cherry-pick` and `--cherry-mark`.
    patch_ids: Option<crate::patch_id::CommitIds<'r>>,
    /// Path limiting and `--simplify-by-decoration`.
    paths: Option<paths::PathFilter>,
    /// `--author`/`--committer` match the identities mapped through this.
    mailmap: Option<mailmap::Mailmap>,
    /// `-S`, `-G`, `--find-object`, `--diff-filter`.
    diff_limit: Option<DiffLimit>,
    /// `-L`: the line log decides what is TREESAME.
    line_log: Option<std::rc::Rc<line_log::LineLog>>,
    /// `--missing`, `--exclude-promisor-objects`: commits passed over.
    missing: Option<missing::Shared>,
    /// Sorted walks shown `--oneline`: what the output needs of each
    /// commit read (see [`compact`]).
    compact: Option<Compact>,
}

/// Commits the walk read, cut to what a `--oneline` entry uses of them
/// (the parents and the subject), for the output. A sorted walk reads
/// every commit before it shows the first one; without these it would
/// read each commit again to show it. An entry is taken out when its
/// commit is shown.
type Compact = std::rc::Rc<std::cell::RefCell<CompactStore>>;

/// See [`Compact`].
#[derive(Default)]
struct CompactStore {
    cur: rgit_hash::OidMap<std::rc::Rc<[u8]>>,
    /// The generation before `cur` (bounded stores only).
    old: rgit_hash::OidMap<std::rc::Rc<[u8]>>,
    /// Entries per generation; 0: unbounded. A streamed walk never shows
    /// some of the commits it reads (those `-n` cuts off or a filter
    /// hides): when a generation is full, the one before it is dropped,
    /// and a commit not found here is read again.
    max: usize,
    /// Nothing but the walk and the entries reads the commits: the walk
    /// reads only their heads ([`Commits::load_head`]).
    heads: bool,
    /// A path-limited walk, which shows few of the commits it reads: it
    /// reads only their headers ([`Commits::load_header`]) and keeps
    /// nothing here; the commits shown are read again.
    headers: bool,
    /// Commits read by their headers so far.
    loaded: u64,
    /// What reading commits again for the output has cost so far, in
    /// whole commits: `shown_cost` per entry.
    shown: u64,
    /// One for an entry, two for an entry with a diff (which reads the
    /// parent as well).
    shown_cost: u64,
    /// Whether the first bytes of a commit may be decoded alone
    /// (`rgit.performance.partialCommits`, off by default): the end of
    /// the commit's zlib stream and its checksum are not looked at then.
    /// Without it every commit is inflated whole, as git does.
    partial: bool,
    /// How often the first bytes of a commit were enough lately: a
    /// moving average, [`FIRST_ALWAYS`] when they always were.
    first_enough: u32,
    /// Commits read since the first bytes were tried last.
    first_skipped: u32,
}

/// The bytes of a commit that usually hold its headers and its subject
/// with the line after it (for 99.6 % of the commits of git's own
/// history and 91.6 % of Linux's; a signed commit has longer headers).
/// More bytes cost every commit, fewer make more commits be read twice.
const HEAD_BYTES: usize = 352;

/// The bytes of a commit that usually hold its headers (99.6 % and 93 %
/// of the same histories).
const HEADER_BYTES: usize = 288;

/// [`CompactStore::first_enough`] when the first bytes always were enough.
const FIRST_ALWAYS: u32 = 1 << 10;

/// Entries per generation of the [`CompactStore`] of a streamed walk.
/// Commits stay in it while they wait in the walk's queue.
const COMPACT_GENERATION: usize = 16384;

impl CompactStore {
    /// A store for a streamed walk.
    fn bounded() -> CompactStore {
        CompactStore {
            max: COMPACT_GENERATION,
            ..Default::default()
        }
    }

    /// The walk reads the commits for what it and the entries need of
    /// them, see [`CompactStore::heads`] and (`headers`)
    /// [`CompactStore::headers`]; `partial`: by their first bytes alone
    /// where those are enough ([`CompactStore::partial`]).
    fn read_heads(&mut self, headers: bool, partial: bool) {
        self.heads = !headers;
        self.headers = headers;
        self.partial = partial;
        self.first_enough = FIRST_ALWAYS;
    }

    fn insert(&mut self, id: ObjectId, data: std::rc::Rc<[u8]>) {
        if self.max != 0 && self.cur.len() >= self.max {
            let fresh = rgit_hash::OidMap::with_capacity_and_hasher(self.max, Default::default());
            self.old = std::mem::replace(&mut self.cur, fresh);
        }
        self.cur.insert(id, data);
    }

    /// How many bytes of the next commit to try first (`bytes` or 0:
    /// none, the whole commit is read right away, which is all there is
    /// without [`CompactStore::partial`]). Decoding them is for nothing
    /// when they are not enough, as for the long headers of signed
    /// commits, and costs more than it saves on a commit where they are:
    /// where they were enough for less than three of four commits
    /// lately, only every sixteenth one is tried.
    fn first(&self, bytes: usize) -> usize {
        if self.partial && (self.first_enough * 4 >= FIRST_ALWAYS * 3 || self.first_skipped >= 15) {
            bytes
        } else {
            0
        }
    }

    /// The first bytes of a commit were tried (`first` is not 0) and
    /// were `enough`, or were not tried.
    fn note_first(&mut self, first: usize, enough: bool) {
        if first == 0 {
            self.first_skipped += 1;
            return;
        }
        self.first_skipped = 0;
        self.first_enough -= self.first_enough / 16;
        if enough {
            self.first_enough += FIRST_ALWAYS / 16;
        }
    }

    /// Whether the next commit is read by its headers alone: not when a
    /// quarter of the commits read so far were read again for the output
    /// (then reading each whole commit once costs less).
    fn header_only(&mut self) -> bool {
        if !self.headers || (self.loaded >= 64 && self.shown * 4 > self.loaded) {
            return false;
        }
        self.loaded += 1;
        true
    }

    fn take(&mut self, id: &ObjectId) -> Option<std::rc::Rc<[u8]>> {
        self.shown += self.shown_cost;
        match self.cur.remove(id) {
            Some(data) => Some(data),
            None if self.old.is_empty() => None,
            None => self.old.remove(id),
        }
    }
}

/// Commit `data` cut as [`Compact`] keeps it: the first header line
/// (`tree`) and the `parent` lines after it, the empty line, and the message through its first paragraph. `None`
/// for commits whose message is in another encoding (kept whole).
fn compact(data: &[u8]) -> Option<Vec<u8>> {
    compact_head(data).map(|(cut, _)| cut)
}

/// [`compact`] for `data` that may be only the start of a commit: also
/// whether the cut is certain to be that of the whole commit, because the
/// line that ends the first paragraph is in `data`.
fn compact_head(data: &[u8]) -> Option<(Vec<u8>, bool)> {
    use bstr::ByteSlice;
    let body = data.find(b"\n\n")? + 1;
    let header = &data[..body];
    if header.starts_with(b"encoding ") || header.find(b"\nencoding ").is_some() {
        return None;
    }
    let mut out = Vec::with_capacity(160);
    for (i, line) in header.split_inclusive(|&b| b == b'\n').enumerate() {
        if i > 0 && !line.starts_with(b"parent ") {
            break;
        }
        out.extend_from_slice(line);
    }
    out.push(b'\n');
    // The subject: blank lines, then the lines up to the next blank one
    // (lines of white space count as blank, as for the subject).
    let msg = &data[body + 1..];
    let mut end = 0;
    let mut started = false;
    let mut ended = false;
    for line in msg.split_inclusive(|&b| b == b'\n') {
        let blank = line.iter().all(u8::is_ascii_whitespace);
        if blank && started {
            // A line cut off in white space may go on with text.
            ended = line.ends_with(b"\n");
            break;
        }
        started |= !blank;
        end += line.len();
    }
    out.extend_from_slice(&msg[..end]);
    Some((out, ended))
}

/// `log -S/-G/--find-object/--diff-filter`: only commits whose diff keeps
/// a change after the filter (Documentation/rev-list-options.adoc,
/// diff-options.adoc). The diff is against the first parent (roots against
/// the empty tree); merges have none unless the first parent counts.
struct DiffLimit {
    repo: crate::repository::Repo,
    opts: crate::diff::options::DiffOpts,
    pathspec: rgit_pathspec::Pathspec,
    /// How merges get their diff: none (never shown), against every
    /// parent (`-m`: shown when one of them passes), against the first
    /// parent, combined (always shown, like git) or the remerge diff.
    merges: MergeDiff,
    /// `--root` / `log.showRoot`: root commits have a diff.
    show_root: bool,
}

impl DiffLimit {
    fn keeps(&self, history: &Repo<'_>, id: &ObjectId) -> Result<bool, Die> {
        let bad = || Die::Fatal(msg::bad_object(&id.to_hex()));
        let (commit, _) = history.read_commit(id).ok_or_else(bad)?;
        let parents = history.parents(id, &commit);
        let tree = commit.tree().map_err(|_| bad())?;
        let parent_tree = |p: &ObjectId| history.tree_of(p).ok_or_else(bad);
        match parents.len() {
            0 if !self.show_root => Ok(false),
            0 => self.keeps_diff(None, &tree),
            1 => self.keeps_diff(Some(parent_tree(&parents[0])?), &tree),
            _ => match self.merges {
                MergeDiff::Off => Ok(false),
                MergeDiff::FirstParent => self.keeps_diff(Some(parent_tree(&parents[0])?), &tree),
                MergeDiff::Separate => {
                    for p in &parents {
                        if self.keeps_diff(Some(parent_tree(p)?), &tree)? {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                MergeDiff::Combined | MergeDiff::Dense => Ok(true),
                MergeDiff::Remerge => {
                    let [ours, theirs] = parents.as_slice() else {
                        return Ok(false);
                    };
                    // As a patch: conflict headers of paths without a
                    // content change count too (`--diff-filter=U`).
                    let patch = crate::diff::options::Formats {
                        patch: true,
                        ..Default::default()
                    };
                    let bytes = crate::diff::remerge::diff(
                        &self.repo,
                        &self.opts,
                        patch,
                        &self.pathspec,
                        [ours, theirs],
                        &tree,
                    )?;
                    Ok(!bytes.is_empty())
                }
            },
        }
    }

    /// Whether the diff of `tree` against `old` (none: the empty tree)
    /// keeps a file pair after the diffcore transformations.
    fn keeps_diff(&self, old: Option<ObjectId>, tree: &ObjectId) -> Result<bool, Die> {
        let mut w = crate::diff::collect::TreeDiff {
            repo: &self.repo,
            pathspec: &self.pathspec,
            recursive: true,
            // `-t`: trees are pairs too (`--find-object=<tree>`).
            show_trees: self.opts.show_trees,
            max_depth: None,
            pairs: Vec::new(),
        };
        w.walk(old.as_ref(), Some(tree), b"")?;
        if let (true, Some(old)) = (self.opts.copies_harder, &old) {
            let files = crate::diff::collect::tree_files(&self.repo, old, &self.pathspec)?;
            w.pairs = crate::diff::collect::with_unmodified(std::mem::take(&mut w.pairs), files);
        }
        let formats = crate::diff::options::Formats {
            raw: true,
            ..Default::default()
        };
        let out = crate::diff::output::Output::new(
            Some(&self.repo),
            self.repo.hash,
            &self.opts,
            formats,
            true,
        )?;
        Ok(!out.diffcore(std::mem::take(&mut w.pairs))?.is_empty())
    }
}

impl Commits<'_, '_> {
    /// [`CommitSource::load`] from the start of commit `id` alone, for a
    /// walk whose entries show nothing but the subject
    /// ([`CompactStore::heads`]): what the entry needs of the commit is
    /// kept for it, and with [`CompactStore::partial`] the commit is
    /// inflated only as far as its headers and its first paragraph go.
    /// `None`: read the commit the usual way (it is not stored whole in
    /// a pack, has an `encoding` header or is damaged).
    fn load_head(&mut self, id: &ObjectId) -> Option<CommitInfo> {
        let store = self.compact.as_ref().filter(|c| c.borrow().heads)?;
        let first = store.borrow().first(HEAD_BYTES);
        let hash = self.repo.objects.hash_kind();
        let mut found = None;
        // Whether the first bytes were enough.
        let mut partial = false;
        self.repo
            .objects
            .with_packed_head(id, ObjectKind::Commit, first, &mut |data, whole| {
                let Some((cut, ended)) = compact_head(data) else {
                    return false;
                };
                if !ended && !whole {
                    return false;
                }
                let Ok(scan) = rgit_object::CommitScan::scan(hash, data) else {
                    return false;
                };
                partial = data.len() <= first;
                let time = scan.committer_time().unwrap_or(0);
                found = Some((scan.parents.unwrap_or_default(), time, cut));
                true
            });
        store.borrow_mut().note_first(first, partial);
        let (parents, time, cut) = found?;
        store.borrow_mut().insert(*id, cut.into());
        let parents = self.repo.walk_parents(id, move || parents);
        Some(CommitInfo { parents, time })
    }

    /// [`CommitSource::load`] of a path-limited walk from the headers of
    /// commit `id` alone ([`CompactStore::headers`]); its tree is noted
    /// for the path filter. `None`: read the whole commit.
    fn load_header(&mut self, id: &ObjectId) -> Option<CommitInfo> {
        let store = self.compact.as_ref()?;
        if !store.borrow_mut().header_only() {
            return None;
        }
        let first = store.borrow().first(HEADER_BYTES);
        let hash = self.repo.objects.hash_kind();
        let mut found = None;
        let mut partial = false;
        self.repo
            .objects
            .with_packed_head(id, ObjectKind::Commit, first, &mut |data, _| {
                use bstr::ByteSlice;
                // The headers end at the empty line.
                let Some(end) = data.find(b"\n\n") else {
                    return false;
                };
                let Ok(tree) = Commit::tree_of_data(hash, &data[..end + 2]) else {
                    return false;
                };
                let Ok(scan) = rgit_object::CommitScan::scan(hash, data) else {
                    return false;
                };
                partial = data.len() <= first;
                let time = scan.committer_time().unwrap_or(0);
                found = Some((tree, scan.parents.unwrap_or_default(), time));
                true
            });
        store.borrow_mut().note_first(first, partial);
        let (tree, parents, time) = found?;
        if let Some(p) = &mut self.paths {
            p.note_tree(id, Some(tree));
        }
        let parents = self.repo.walk_parents(id, move || parents);
        Some(CommitInfo { parents, time })
    }
}

impl CommitSource for Commits<'_, '_> {
    type Error = ObjectId;
    fn load(&mut self, id: &ObjectId) -> Result<CommitInfo, ObjectId> {
        if let Some(m) = &self.missing {
            let mut m = m.borrow_mut();
            let pass_over = if m.excludes(id) {
                true
            } else if m.tolerates_commits(id) && !self.repo.objects.contains(id) {
                if m.missing(id, "commit", None).is_err() {
                    return Err(*id);
                }
                true
            } else {
                false
            };
            if pass_over {
                m.hide(id);
                return Ok(CommitInfo {
                    parents: Vec::new(),
                    time: 0,
                });
            }
        }
        if let Some((parents, time)) = self.line_log.as_ref().and_then(|l| l.walked(id)) {
            return Ok(CommitInfo { parents, time });
        }
        match self.repo.objects.graph_commit(id) {
            Ok(Some(c)) => {
                return Ok(CommitInfo {
                    parents: c.parents,
                    time: c.time,
                });
            }
            Ok(None) => {}
            Err(e) => {
                for l in &e.errors {
                    crate::argv::errln(&format!("error: {l}"));
                }
                return Err(*id);
            }
        }
        if self.paths.is_some() {
            if let Some(info) = self.load_header(id) {
                return Ok(info);
            }
            let (commit, _) = self.repo.read_commit(id).ok_or(*id)?;
            if let Some(p) = &mut self.paths {
                p.note_tree(id, commit.tree().ok());
            }
            let time = commit
                .committer()
                .and_then(|c| c.time())
                .map_or(0, |t| t.seconds);
            return Ok(CommitInfo {
                parents: self.repo.parents(id, &commit),
                time,
            });
        }
        if let Some(info) = self.load_head(id) {
            return Ok(info);
        }
        // Only the parents and the committer time: scanned, not parsed.
        let (kind, data) = self
            .repo
            .objects
            .read_shared(id)
            .ok()
            .flatten()
            .ok_or(*id)?;
        if kind != ObjectKind::Commit {
            return Err(*id);
        }
        let scan =
            rgit_object::CommitScan::scan(self.repo.objects.hash_kind(), &data).map_err(|_| *id)?;
        if let Some(c) = &self.compact {
            let kept: std::rc::Rc<[u8]> = match compact(&data) {
                Some(cut) => cut.into(),
                None => data.clone(),
            };
            c.borrow_mut().insert(*id, kept);
        }
        let time = scan.committer_time().unwrap_or(0);
        let parents = self
            .repo
            .walk_parents(id, move || scan.parents.unwrap_or_default());
        Ok(CommitInfo { parents, time })
    }

    fn author_time(&mut self, id: &ObjectId) -> Result<Option<i64>, ObjectId> {
        let (commit, _) = self.repo.read_commit(id).ok_or(*id)?;
        Ok(commit.author().and_then(|a| a.time()).map(|t| t.seconds))
    }

    fn include(&mut self, id: &ObjectId) -> Result<bool, ObjectId> {
        if self
            .missing
            .as_ref()
            .is_some_and(|m| m.borrow().is_hidden(id))
        {
            return Ok(false);
        }
        if let Some(limit) = &self.diff_limit {
            match limit.keeps(self.repo, id) {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(Die::Fatal(m)) => {
                    // A failing textconv filter is fatal like in git.
                    crate::argv::errln(&format!("fatal: {m}"));
                    rgit_fs::exit(128);
                }
                Err(_) => return Err(*id),
            }
        }
        let Some(grep) = &self.grep else {
            return Ok(true);
        };
        let (_, raw) = self.repo.read_commit(id).ok_or(*id)?;
        let raw = recode::for_grep(&raw, &self.grep_encoding);
        Ok(match &self.mailmap {
            Some(mm) => grep.matches(&mm.rewrite_object(ObjectKind::Commit, &raw)),
            None => grep.matches(&raw),
        })
    }

    fn patch_equivalent(
        &mut self,
        left: &[ObjectId],
        right: &[ObjectId],
    ) -> Result<std::collections::HashSet<ObjectId>, ObjectId> {
        Ok(match &self.patch_ids {
            Some(ids) => ids.equivalent(left, right),
            None => std::collections::HashSet::new(),
        })
    }
    fn treesame(&mut self, id: &ObjectId, parent: Option<&ObjectId>) -> Result<bool, ObjectId> {
        if let Some(l) = &self.line_log {
            return Ok(l.treesame(id, parent));
        }
        match &mut self.paths {
            Some(p) => p.treesame(self.repo, id, parent),
            None => Ok(false),
        }
    }

    fn only_added(&mut self, id: &ObjectId, parent: &ObjectId) -> Result<bool, ObjectId> {
        match &mut self.paths {
            Some(p) => p.only_added(self.repo, id, parent),
            None => Ok(false),
        }
    }
}

/// `log --follow` (or `log.follow` with exactly one path): the filter.
fn follow_filter(
    ctx: &Context,
    repo: &Repo<'_>,
    cmd: Command,
    opts: &Options,
    paths: &[String],
) -> Result<Option<follow::Follow>, Die> {
    if cmd != Command::Log {
        return Ok(None);
    }
    let wanted = match opts.follow {
        Some(f) => f,
        None => paths.len() == 1 && repo.config.bool("log.follow").ok().flatten() == Some(true),
    };
    if !wanted {
        return Ok(None);
    }
    // `--full-diff` leaves the diff without the pathspec, which git
    // reports the same way.
    if paths.len() != 1 || opts.full_diff {
        return Err(Die::Fatal(msg::FOLLOW_ONE_PATHSPEC.to_string()));
    }
    let pathspec = paths::parse_pathspec(ctx, repo, paths)?;
    let Some(item) = pathspec.items().first() else {
        return Err(Die::Fatal(msg::FOLLOW_ONE_PATHSPEC.to_string()));
    };
    // Only `top` and `literal` magic can be followed.
    let unsupported: Vec<&str> = item
        .magic()
        .iter()
        .filter(|w| {
            !matches!(
                w,
                rgit_pathspec::MagicWord::Top | rgit_pathspec::MagicWord::Literal
            )
        })
        .map(|w| w.name())
        .collect();
    if !unsupported.is_empty() {
        if opts.follow.is_none() {
            // `log.follow` quietly does not apply.
            return Ok(None);
        }
        return Err(Die::Fatal(msg::follow_magic(&unsupported)));
    }
    let plain = !item.has_wildcard() && !item.is_exclude() && item.magic().is_empty();
    let path = item.pattern().to_vec();
    Ok(Some(follow::Follow::new(
        path,
        (!plain).then_some(pathspec.clone()),
    )))
}

/// `log -L`: check the options and run the line log from the one commit
/// given.
fn setup_line_log(
    ctx: &Context,
    repo: &Repo<'_>,
    opts: &Options,
    resolved: &Resolved,
) -> Result<line_log::LineLog, Die> {
    if !resolved.paths.is_empty() {
        return Err(Die::Fatal(msg::LINE_LOG_PATHSPEC.to_string()));
    }
    let d = &opts.diff;
    if d.stat
        || d.numstat
        || d.shortstat
        || d.dirstat.is_some()
        || d.check
        || d.compact_summary
        || opts.full_diff
    {
        return Err(Die::Fatal(msg::LINE_LOG_FORMAT.to_string()));
    }
    let mut tip: Option<(ObjectId, &str)> = None;
    let mut excluded = Vec::new();
    for ((id, neg, _), name) in resolved.commits.iter().zip(&resolved.sources) {
        if *neg {
            excluded.push(*id);
            continue;
        }
        match tip {
            Some((t, n)) if t != *id => {
                return Err(Die::Fatal(msg::line_log_two_tips(name, n)));
            }
            _ => tip = Some((*id, name)),
        }
    }
    let Some((tip, _)) = tip else {
        return Err(Die::Fatal(msg::LINE_LOG_NO_COMMIT.to_string()));
    };
    let rrepo = crate::repository::Repo::open(ctx, Mode::Required)?;
    rrepo.attributes_without_index()?;
    let mut args = Vec::new();
    for a in &opts.line_ranges {
        let (range, path) = line_log::split_arg(a)?;
        let path = rrepo
            .prefix_path(path.as_bytes())
            .map(|p| String::from_utf8_lossy(&p).into_owned())
            .unwrap_or(path);
        args.push((range, path));
    }
    let algorithm = match d.algorithm {
        Some(a) => a,
        None => repo
            .config
            .string("diff.algorithm")
            .ok()
            .flatten()
            .and_then(|v| rgit_diff::Algorithm::parse(&v.to_string()))
            .map_or(rgit_diff::Algorithm::Myers, |(a, _)| a),
    };
    let diff = rgit_diff::DiffOptions {
        algorithm,
        minimal: d.minimal.unwrap_or(false),
        indent_heuristic: d.indent_heuristic.unwrap_or(true),
        ..Default::default()
    };
    // Whitespace options hide changes from the patch but not from the
    // walk (observed).
    let display = (d.whitespace.any() || d.ignore_blank_lines).then(|| rgit_diff::DiffOptions {
        whitespace: d.whitespace,
        ignore_blank_lines: d.ignore_blank_lines,
        ..diff.clone()
    });
    let funcname = move |path: &[u8]| -> Option<rgit_diff::FuncName> {
        match rrepo.converter().ok()?.attr(path, b"diff") {
            rgit_attr::State::Value(v) => {
                crate::diff::driver::load(&rrepo.config, &String::from_utf8_lossy(&v))
                    .ok()?
                    .funcname
            }
            _ => None,
        }
    };
    let settings = line_log::Settings {
        diff,
        display,
        first_parent: opts.walk.first_parent,
        all_parents: opts.walk.simplify_merges || opts.walk.ancestry_path,
        funcname: Box::new(funcname),
    };
    line_log::LineLog::compute(repo, &args, tip, &excluded, &settings)
}

/// Set up path limiting (`<paths>`, `--simplify-by-decoration`) for the
/// walk: the filter, and the walk options it needs.
fn path_filter(
    ctx: &Context,
    repo: &Repo<'_>,
    opts: &Options,
    paths: &[String],
    walk: &mut rgit_revwalk::walk::WalkOptions,
) -> Result<Option<paths::PathFilter>, Die> {
    if paths.is_empty() && !opts.simplify_by_decoration {
        return Ok(None);
    }
    let pathspec = paths::parse_pathspec(ctx, repo, paths)?;
    let decorations = opts.simplify_by_decoration.then(|| {
        // The same decorations `log` shows (`--decorate-refs*`,
        // `--clear-decorations`, `log.excludeDecoration`).
        decorate::load(repo, &opts.decorate_filter)
    });
    walk.prune = true;
    walk.rewrite_parents |= opts.parents || opts.children || opts.graph;
    let mut filter = paths::PathFilter::new(pathspec, decorations);
    filter.use_bloom = !opts.walk_reflogs;
    Ok(Some(filter))
}

/// `git show` (Documentation/git-show.adoc): `argv` without the command
/// name.
pub fn show_main(ctx: &Context, argv: &[String]) -> Result<i32, Die> {
    run_main(ctx, Command::Log, argv, true)
}

/// `git whatchanged` (Documentation/git-whatchanged.adoc): `log` that
/// shows the raw diff unless another format (or none) is asked for, and
/// only the commits that change something: an empty commit is left out,
/// and so is a merge unless `-m`, `-c` or `--cc` asks for its diff
/// (`--first-parent` alone does not). `-h` shows `log`'s usage.
pub fn whatchanged_main(ctx: &Context, argv: &[String]) -> Result<i32, Die> {
    if matches!(argv.first().map(String::as_str), Some("-h" | "--help-all")) {
        return run_main(ctx, Command::Log, argv, false);
    }
    let mut opts = Options::parse(Command::Log, argv)?;
    // `-c`, `--cc` and `--remerge-diff` bring their patch format.
    if !opts.diff.no_output && !any_format(&opts.diff) && opts.merges_patch == MergesPatch::None {
        opts.diff.raw = true;
    }
    opts.changed_only = true;
    opts.merges.get_or_insert(MergeDiff::Off);
    run_parsed(ctx, Command::Log, opts)
}

/// `git diff-tree` with `-v`, `--pretty` or `--format`: the given commits
/// shown like `show` does, but with plumbing diffs (`argv` as for `show`).
pub fn diff_tree_show(ctx: &Context, argv: &[String]) -> Result<i32, Die> {
    let mut opts = Options::parse(Command::Log, argv)?;
    opts.show = true;
    opts.plumbing = true;
    run_parsed(ctx, Command::Log, opts)
}

/// Set up the repository, parse `argv` and run `cmd`.
pub fn main(ctx: &Context, cmd: Command, argv: &[String]) -> Result<i32, Die> {
    run_main(ctx, cmd, argv, false)
}

fn run_main(ctx: &Context, cmd: Command, argv: &[String], show: bool) -> Result<i32, Die> {
    // `-h` and `--help-all` work outside a repository and print to stdout.
    if let Some(first @ ("-h" | "--help-all")) = argv.first().map(String::as_str) {
        let text = match (cmd, first) {
            (Command::RevList, _) => msg::REV_LIST_USAGE,
            (Command::Log, "-h") => msg::LOG_USAGE,
            (Command::Log, _) => msg::LOG_USAGE_ALL,
        };
        let _ = rgit_fs::stdio::stdout().write_all(text.as_bytes());
        return Ok(0);
    }
    let mut opts = Options::parse(cmd, argv)?;
    opts.show = show;
    run_parsed(ctx, cmd, opts)
}

fn run_parsed(ctx: &Context, cmd: Command, mut opts: Options) -> Result<i32, Die> {
    opts.diff.rotate_lenient = true;
    // `-L` shows patches unless another format (or none) is asked for.
    if cmd == Command::Log
        && !opts.line_ranges.is_empty()
        && !opts.diff.no_output
        && !any_format(&opts.diff)
    {
        opts.diff.patch = true;
    }
    let setup = repo::setup(ctx, Mode::Required)?;
    let kind = setup.format.object_format;
    let config = revisions::load_config(ctx, &setup)?;
    opts.apply_config(cmd, &config)?;
    let rev_opts = revisions::options(ctx, &config, kind)?;
    let shallow = std::env::var_os("GIT_SHALLOW_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| setup.common_dir.join("shallow"));
    let mut objects = Objects::new(revisions::objects_dir(&setup), kind, &shallow);
    if opts.objects.is_some() && config.get("core.deltaBaseCacheLimit").is_none() {
        // Listing the objects reads the trees of each commit right after
        // those of the commit before: the bases of their deltas were read
        // shortly before, and a third of the usual cache reads git.git as
        // fast with 90 MB less.
        objects
            .odb()
            .set_delta_base_cache_limit(OBJECTS_DELTA_BASE_CACHE_LIMIT);
    }
    objects.use_delta_base_cache_limit(&config);
    let refs = Refs::new(&setup, kind);
    objects.use_replace_refs(&refs, &config, ctx.no_replace_objects);
    objects.use_grafts(&setup.common_dir, &config);
    objects.set_large_object_options(
        rgit_odb::LargeObjectOptions::from_config(&config).map_err(|e| Die::from_error(&e))?,
    );
    objects.use_commit_graph(&config, &setup);
    let cfg = Config(&config);
    let index = IndexFile::new(&setup, kind);
    let work_tree = setup.work_tree.clone().map(WorkTree);
    let rev_repo = revision::Repo {
        objects: &objects,
        refs: &refs,
        config: &cfg,
        index: Some(&index),
        work_tree: work_tree
            .as_ref()
            .map(|w| w as &dyn revision::WorkTreeLookup),
        work_tree_info: revisions::work_tree_info(&setup),
    };
    let resolver = Resolver::new(rev_repo, rev_opts);
    let repo = Repo {
        setup: &setup,
        config: &config,
        objects: &objects,
        refs: &refs,
        resolver: &resolver,
    };
    if opts.stdin {
        let mut input = Vec::new();
        let _ = std::io::stdin().lock().read_to_end(&mut input);
        opts.read_stdin(&input)?;
    }
    if opts.bisect {
        let terms = crate::commands::bisect::terms_of(&setup);
        let (new, old) = (
            format!("refs/bisect/{}", terms.new),
            format!("refs/bisect/{}", terms.old),
        );
        let (mut has_new, mut has_old) = (false, false);
        let _ = refs.for_each_ref("refs/bisect/", &mut |name, _| {
            has_new |= name.starts_with(&new);
            has_old |= name.starts_with(&old);
        });
        opts.push_bisect_refs(&terms.new, &terms.old, has_new, has_old);
    }
    if opts.has_no_tips() && !opts.stdin && !opts.bisect && !opts.merge {
        match cmd {
            // See `run`: `--objects` without revisions lists nothing.
            Command::RevList if opts.objects.is_some() && opts.default_rev.is_none() => {}
            Command::RevList if opts.default_rev.is_none() => {
                let _ = std::io::stderr().write_all(msg::REV_LIST_USAGE.as_bytes());
                return Err(Die::Exit(rgit_options::EXIT_USAGE));
            }
            _ => match repo.default_revision(cmd, &opts) {
                Ok(rev) => opts.push_default(rev.as_deref().unwrap_or("HEAD")),
                Err(e) => {
                    if cmd == Command::Log {
                        crate::pager::setup_for(ctx, &config, "log", true)?;
                    }
                    return Err(e);
                }
            },
        }
    }
    run(ctx, &repo, cmd, &opts)
}

/// The commits `cherry-pick` and `revert` work on, in the order they are
/// applied (git-cherry-pick(1)): the arguments are revision arguments of
/// `rev-list`; without a range or an excluded commit nothing is walked and
/// the commits keep their command-line order (`--no-walk=unsorted`),
/// otherwise the walk's output is applied oldest first (`oldest_first`,
/// cherry-pick) or newest first (revert).
///
/// Trees and blobs among the arguments come back in
/// [`SequencerCommits::other`] (name and kind).
pub fn sequencer_commits(
    ctx: &Context,
    argv: &[String],
    oldest_first: bool,
) -> Result<SequencerCommits, Die> {
    // A commit limit (`-<n>`, `-n <n>`, `--max-count`) asks for a walk.
    let mut args = Vec::new();
    let max_count = |a: &String| {
        a == "-n"
            || a.starts_with("--max-count")
            || (a.len() > 1 && a.starts_with('-') && a[1..].bytes().all(|b| b.is_ascii_digit()))
            || (a.starts_with("-n") && a[2..].bytes().all(|b| b.is_ascii_digit()) && a.len() > 2)
    };
    if !argv.iter().any(max_count) {
        args.push("--no-walk=unsorted".to_owned());
    }
    args.extend(argv.iter().cloned());
    let walked = walk_args(ctx, &args, true, false)?;
    let mut commits = walked.commits;
    if oldest_first && (walked.limited || !walked.unsorted) {
        commits.reverse();
    }
    Ok(SequencerCommits {
        commits,
        other: walked.other,
    })
}

/// The commits the `rev-list` arguments `args` select, in the order of
/// the walk (newest first unless the arguments say otherwise).
pub fn walk_commits(ctx: &Context, args: &[String]) -> Result<Vec<ObjectId>, Die> {
    Ok(walk_args(ctx, args, false, false)?.commits)
}

thread_local! {
    /// Output of [`log_captured`] (instead of standard output).
    static CAPTURE: std::cell::RefCell<Option<Vec<u8>>> = const { std::cell::RefCell::new(None) };
}

/// Run `git log <args>` (without a pager) and return its output instead of
/// writing it (`format-rev`).
pub fn log_captured(ctx: &Context, args: &[String]) -> Result<Vec<u8>, Die> {
    CAPTURE.with_borrow_mut(|c| *c = Some(Vec::new()));
    let result = main(ctx, Command::Log, args);
    let out = CAPTURE.with_borrow_mut(Option::take).unwrap_or_default();
    result.map(|_| out)
}

/// Whether `rev-list` accepts the option `arg` on its own (for commands
/// that pass unknown options on to a revision walk).
pub fn is_rev_list_option(arg: &str) -> bool {
    Options::parse(Command::Log, std::slice::from_ref(&arg.to_owned())).is_ok()
}

/// The commits `rev-list <args>` lists, in walk order, each with its
/// parents (for `bisect`).
pub fn walk_with_parents(
    ctx: &Context,
    args: &[String],
) -> Result<Vec<(ObjectId, Vec<ObjectId>)>, Die> {
    let walked = walk_args(ctx, args, false, false)?;
    Ok(walked.commits.into_iter().zip(walked.parents).collect())
}

/// The candidates of a bisection: the commits `rev-list <args>` lists as
/// `rev-list --bisect` counts them ([`bisect::from_walk`]).
pub fn walk_bisect_candidates(
    ctx: &Context,
    args: &[String],
) -> Result<Vec<bisect::Candidate>, Die> {
    Ok(walk_args(ctx, args, false, true)?.candidates)
}

/// The commits `rev-list <args>` lists, in walk order, each with its
/// `--cherry-mark` mark (an equivalent change on the other side).
pub fn walk_marked(ctx: &Context, args: &[String]) -> Result<Vec<(ObjectId, bool)>, Die> {
    let walked = walk_args(ctx, args, false, false)?;
    Ok(walked.commits.into_iter().zip(walked.same).collect())
}

/// What `fast-export` exports: [`walk_export`].
pub struct ExportWalk {
    /// The commits, parents before children (`--topo-order --reverse`).
    pub commits: Vec<ObjectId>,
    /// The parents of each commit as the walk saw them (rewritten when
    /// paths limit the walk).
    pub parents: HashMap<ObjectId, Vec<ObjectId>>,
    /// Committer times of the commits.
    pub times: HashMap<ObjectId, i64>,
    /// The starting points in command-line order: `(object, excluded,
    /// argument or ref name)`.
    pub tips: Vec<(ObjectId, bool, String)>,
    /// The paths limiting the walk.
    pub paths: Vec<String>,
}

/// The commits `rev-list --topo-order --reverse <args>` lists, for
/// `fast-export`, with the starting points as given.
pub fn walk_export(ctx: &Context, args: &[String]) -> Result<ExportWalk, Die> {
    let mut opts = Options::parse(Command::RevList, args)?;
    let setup = repo::setup(ctx, Mode::Required)?;
    let kind = setup.format.object_format;
    let config = revisions::load_config(ctx, &setup)?;
    let rev_opts = revisions::options(ctx, &config, kind)?;
    let shallow = setup.common_dir.join("shallow");
    let mut objects = Objects::new(revisions::objects_dir(&setup), kind, &shallow);
    objects.use_delta_base_cache_limit(&config);
    let refs = Refs::new(&setup, kind);
    objects.use_replace_refs(&refs, &config, ctx.no_replace_objects);
    let cfg = Config(&config);
    let index = IndexFile::new(&setup, kind);
    let work_tree = setup.work_tree.clone().map(WorkTree);
    let rev_repo = revision::Repo {
        objects: &objects,
        refs: &refs,
        config: &cfg,
        index: Some(&index),
        work_tree: work_tree
            .as_ref()
            .map(|w| w as &dyn revision::WorkTreeLookup),
        work_tree_info: revisions::work_tree_info(&setup),
    };
    let resolver = Resolver::new(rev_repo, rev_opts);
    let repo = Repo {
        setup: &setup,
        config: &config,
        objects: &objects,
        refs: &refs,
        resolver: &resolver,
    };
    if opts.stdin {
        let mut input = Vec::new();
        let _ = std::io::stdin().lock().read_to_end(&mut input);
        opts.read_stdin(&input)?;
    }
    let resolved = tips::resolve(&repo, &opts)?;
    let walk_error = |id: ObjectId| Die::Fatal(msg::bad_object(&id.to_hex()));
    let mut walk_opts = opts.walk.clone();
    walk_opts.order = rgit_revwalk::walk::Order::Topo;
    walk_opts.reverse = true;
    walk_opts.rewrite_parents = true;
    let paths = path_filter(ctx, &repo, &opts, &resolved.paths, &mut walk_opts)?;
    let mut walk = Walk::new(
        Commits {
            repo: &repo,
            grep: None,
            grep_encoding: Vec::new(),
            patch_ids: None,
            paths,
            mailmap: None,
            diff_limit: None,
            line_log: None,
            missing: None,
            compact: None,
        },
        walk_opts,
    );
    for (id, negative, side) in &resolved.commits {
        walk.push_side(id, *negative, *side).map_err(walk_error)?;
    }
    let mut out = ExportWalk {
        commits: Vec::new(),
        parents: HashMap::new(),
        times: HashMap::new(),
        tips: resolved.tips.clone(),
        paths: resolved.paths.clone(),
    };
    while let Some(s) = walk.next_shown().map_err(walk_error)? {
        if s.boundary {
            continue;
        }
        out.commits.push(s.id);
        out.parents.insert(
            s.id,
            walk.parents(&s.id)
                .map(<[ObjectId]>::to_vec)
                .unwrap_or_default(),
        );
        if let Some(t) = walk.time(&s.id) {
            out.times.insert(s.id, t);
        }
    }
    Ok(out)
}

/// What `backfill` walks: [`walk_backfill`].
pub struct BackfillWalk {
    /// The commits the revision arguments select, in walk order.
    pub commits: Vec<ObjectId>,
    /// Excluded parents of those commits (the edges of a range).
    pub edges: Vec<ObjectId>,
    /// The paths limiting the walk.
    pub paths: Vec<String>,
}

/// The commits `rev-list <args>` selects for `backfill` (`HEAD` when no
/// revision is given), with the excluded parents of the selected commits
/// when `edges` is set.
pub fn walk_backfill(ctx: &Context, args: &[String], edges: bool) -> Result<BackfillWalk, Die> {
    let mut opts = Options::parse(Command::Log, args)?;
    let setup = repo::setup(ctx, Mode::Required)?;
    let kind = setup.format.object_format;
    let config = revisions::load_config(ctx, &setup)?;
    let rev_opts = revisions::options(ctx, &config, kind)?;
    let shallow = setup.common_dir.join("shallow");
    let mut objects = Objects::new(revisions::objects_dir(&setup), kind, &shallow);
    objects.use_delta_base_cache_limit(&config);
    let refs = Refs::new(&setup, kind);
    objects.use_replace_refs(&refs, &config, ctx.no_replace_objects);
    objects.use_grafts(&setup.common_dir, &config);
    objects.use_commit_graph(&config, &setup);
    let cfg = Config(&config);
    let index = IndexFile::new(&setup, kind);
    let work_tree = setup.work_tree.clone().map(WorkTree);
    let rev_repo = revision::Repo {
        objects: &objects,
        refs: &refs,
        config: &cfg,
        index: Some(&index),
        work_tree: work_tree
            .as_ref()
            .map(|w| w as &dyn revision::WorkTreeLookup),
        work_tree_info: revisions::work_tree_info(&setup),
    };
    let resolver = Resolver::new(rev_repo, rev_opts);
    let repo = Repo {
        setup: &setup,
        config: &config,
        objects: &objects,
        refs: &refs,
        resolver: &resolver,
    };
    if opts.stdin {
        let mut input = Vec::new();
        let _ = std::io::stdin().lock().read_to_end(&mut input);
        opts.read_stdin(&input)?;
    }
    if opts.has_no_tips() {
        opts.push_default("HEAD");
    }
    let resolved = tips::resolve(&repo, &opts)?;
    let walk_error = |id: ObjectId| Die::Fatal(msg::bad_object(&id.to_hex()));
    let mut walk_opts = opts.walk.clone();
    walk_opts.rewrite_parents = true;
    let paths = path_filter(ctx, &repo, &opts, &resolved.paths, &mut walk_opts)?;
    let mut walk = Walk::new(
        Commits {
            repo: &repo,
            grep: None,
            grep_encoding: Vec::new(),
            patch_ids: None,
            paths,
            mailmap: None,
            diff_limit: None,
            line_log: None,
            missing: None,
            compact: None,
        },
        walk_opts,
    );
    for (id, negative, side) in &resolved.commits {
        walk.push_side(id, *negative, *side).map_err(walk_error)?;
    }
    let mut out = BackfillWalk {
        commits: Vec::new(),
        edges: Vec::new(),
        paths: resolved.paths.clone(),
    };
    while let Some(s) = walk.next_shown().map_err(|id| walk_die(&walk, id))? {
        if !s.boundary {
            out.commits.push(s.id);
        }
    }
    if edges {
        let mut seen = std::collections::HashSet::new();
        for c in &out.commits {
            for p in walk.parents(c).unwrap_or_default() {
                if walk.is_uninteresting(p) && seen.insert(*p) {
                    out.edges.push(*p);
                }
            }
        }
    }
    Ok(out)
}

/// The result of [`walk_args`].
struct Walked {
    commits: Vec<ObjectId>,
    /// The parents of each commit as the walk read them.
    parents: Vec<Vec<ObjectId>>,
    /// `--cherry-mark`: each commit has an equivalent on the other side.
    same: Vec<bool>,
    other: Vec<(Vec<u8>, ObjectKind)>,
    /// A negative commit limited the walk.
    limited: bool,
    /// `--no-walk=unsorted`.
    unsorted: bool,
    /// The bisection candidates of the walk, when asked for.
    candidates: Vec<bisect::Candidate>,
}

/// Walk the commits `args` select; an argument that names nothing is a
/// "bad revision".
/// `revisions_only`: the arguments cannot be file names (cherry-pick and
/// revert take no paths), so a name that is also a file is no ambiguity.
/// This matters on case-insensitive file systems (tag `b`, file `B`).
/// `candidates`: also the bisection candidates of the walk.
fn walk_args(
    ctx: &Context,
    args: &[String],
    revisions_only: bool,
    candidates: bool,
) -> Result<Walked, Die> {
    let mut opts = Options::parse(Command::Log, args)?;
    opts.dashdash |= revisions_only;
    let setup = repo::setup(ctx, Mode::Required)?;
    let kind = setup.format.object_format;
    let config = revisions::load_config(ctx, &setup)?;
    opts.apply_grep_config(&config);
    let rev_opts = revisions::options(ctx, &config, kind)?;
    let shallow = setup.common_dir.join("shallow");
    let mut objects = Objects::new(revisions::objects_dir(&setup), kind, &shallow);
    objects.use_delta_base_cache_limit(&config);
    let refs = Refs::new(&setup, kind);
    objects.use_replace_refs(&refs, &config, ctx.no_replace_objects);
    objects.use_grafts(&setup.common_dir, &config);
    objects.set_large_object_options(
        rgit_odb::LargeObjectOptions::from_config(&config).map_err(|e| Die::from_error(&e))?,
    );
    objects.use_commit_graph(&config, &setup);
    let cfg = Config(&config);
    let index = IndexFile::new(&setup, kind);
    let work_tree = setup.work_tree.clone().map(WorkTree);
    let rev_repo = revision::Repo {
        objects: &objects,
        refs: &refs,
        config: &cfg,
        index: Some(&index),
        work_tree: work_tree
            .as_ref()
            .map(|w| w as &dyn revision::WorkTreeLookup),
        work_tree_info: revisions::work_tree_info(&setup),
    };
    let resolver = Resolver::new(rev_repo, rev_opts);
    let repo = Repo {
        setup: &setup,
        config: &config,
        objects: &objects,
        refs: &refs,
        resolver: &resolver,
    };
    // An argument that names nothing is a "bad revision" here.
    if opts.stdin {
        let mut input = Vec::new();
        let _ = std::io::stdin().lock().read_to_end(&mut input);
        opts.read_stdin(&input)?;
    }
    let resolved = tips::resolve_with(&repo, &opts, false).map_err(|e| match e {
        Die::Fatal(m) => {
            let bad = opts.tips.iter().find_map(|t| match t {
                options::Tip::Rev { arg, .. }
                    if m == msg::ambiguous_argument(arg)
                        || m == msg::not_supported("path limiting") =>
                {
                    Some(arg.clone())
                }
                _ => None,
            });
            match bad {
                Some(arg) => Die::Fatal(msg::bad_revision(&arg)),
                None => Die::Fatal(m),
            }
        }
        e => e,
    })?;
    let other = resolved
        .pending
        .iter()
        .map(|p| (p.name.clone(), p.kind))
        .collect();
    let grep = if opts.grep.is_empty() {
        None
    } else {
        Some(CommitGrep::new(&opts.grep).map_err(Die::Fatal)?)
    };
    let walk_error = |id: ObjectId| Die::Fatal(msg::bad_object(&id.to_hex()));
    let limited = resolved.commits.iter().any(|c| c.1);
    let unsorted = opts.walk.no_walk == Some(rgit_revwalk::walk::NoWalk::Unsorted);
    let cherry_repo = if opts.walk.cherry_pick || opts.walk.cherry_mark {
        Some(crate::repository::Repo::open(ctx, Mode::Required)?)
    } else {
        None
    };
    let mut walk_opts = opts.walk.clone();
    // The parents link the selected commits (bisect counts through them).
    walk_opts.rewrite_parents = true;
    let paths = path_filter(ctx, &repo, &opts, &resolved.paths, &mut walk_opts)?;
    let mut walk = Walk::new(
        Commits {
            repo: &repo,
            grep,
            grep_encoding: grep_encoding(&repo, &opts),
            patch_ids: match &cherry_repo {
                Some(r) => Some(
                    crate::patch_id::CommitIds::new(r).with_pathspec(paths::parse_pathspec(
                        ctx,
                        &repo,
                        &resolved.paths,
                    )?),
                ),
                None => None,
            },
            paths,
            mailmap: None,
            diff_limit: None,
            line_log: None,
            missing: None,
            compact: None,
        },
        walk_opts,
    );
    for (id, negative, side) in &resolved.commits {
        walk.push_side(id, *negative, *side).map_err(walk_error)?;
    }
    // `--ancestry-path=<commit>`, as in `run`.
    for arg in &opts.ancestry {
        let id = repo
            .resolver
            .resolve(arg)
            .and_then(|id| repo.resolver.peel_to_commit(&id))
            .map_err(|_| Die::Fatal(msg::bad_revision(arg)))?;
        walk.ancestry_target(&id).map_err(walk_error)?;
    }
    let mut commits = Vec::new();
    let mut parents = Vec::new();
    let mut same = Vec::new();
    while let Some(s) = walk.next_shown().map_err(|id| walk_die(&walk, id))? {
        commits.push(s.id);
        same.push(s.same);
        parents.push(
            walk.parents(&s.id)
                .map(<[ObjectId]>::to_vec)
                .unwrap_or_default(),
        );
    }
    let candidates = if candidates {
        bisect::from_walk(
            &walk,
            &commits,
            opts.walk.first_parent,
            opts.walk.simplify_merges,
        )
    } else {
        Vec::new()
    };
    Ok(Walked {
        commits,
        parents,
        same,
        other,
        limited,
        unsorted,
        candidates,
    })
}

/// One commit of [`walk_formatted`].
pub struct LogItem {
    /// The commit in the output encoding.
    pub commit: Commit,
    /// Each of the requested user formats expanded for this commit.
    pub expanded: Vec<Vec<u8>>,
}

/// The commits `log <args>` shows (from `HEAD` without revisions), each
/// with the user formats `formats` expanded, and the repository's
/// mailmap (`shortlog`).
pub fn walk_formatted(
    ctx: &Context,
    args: &[String],
    formats: &[Vec<u8>],
) -> Result<(Vec<LogItem>, mailmap::Mailmap), Die> {
    let mut opts = Options::parse(Command::Log, args)?;
    let setup = repo::setup(ctx, Mode::Required)?;
    let kind = setup.format.object_format;
    let config = revisions::load_config(ctx, &setup)?;
    opts.apply_config(Command::Log, &config)?;
    let rev_opts = revisions::options(ctx, &config, kind)?;
    let shallow = setup.common_dir.join("shallow");
    let mut objects = Objects::new(revisions::objects_dir(&setup), kind, &shallow);
    objects.use_delta_base_cache_limit(&config);
    let refs = Refs::new(&setup, kind);
    objects.use_replace_refs(&refs, &config, ctx.no_replace_objects);
    objects.use_grafts(&setup.common_dir, &config);
    objects.set_large_object_options(
        rgit_odb::LargeObjectOptions::from_config(&config).map_err(|e| Die::from_error(&e))?,
    );
    objects.use_commit_graph(&config, &setup);
    let cfg = Config(&config);
    let index = IndexFile::new(&setup, kind);
    let work_tree = setup.work_tree.clone().map(WorkTree);
    let rev_repo = revision::Repo {
        objects: &objects,
        refs: &refs,
        config: &cfg,
        index: Some(&index),
        work_tree: work_tree
            .as_ref()
            .map(|w| w as &dyn revision::WorkTreeLookup),
        work_tree_info: revisions::work_tree_info(&setup),
    };
    let resolver = Resolver::new(rev_repo, rev_opts);
    let repo = Repo {
        setup: &setup,
        config: &config,
        objects: &objects,
        refs: &refs,
        resolver: &resolver,
    };
    if opts.has_no_tips() {
        opts.push_default("HEAD");
    }
    let resolved = tips::resolve(&repo, &opts)?;
    let grep = if opts.grep.is_empty() {
        None
    } else {
        Some(CommitGrep::new(&opts.grep).map_err(Die::Fatal)?)
    };
    let walk_error = |id: ObjectId| Die::Fatal(msg::bad_object(&id.to_hex()));
    let mut walk = Walk::new(
        Commits {
            repo: &repo,
            grep,
            grep_encoding: grep_encoding(&repo, &opts),
            patch_ids: None,
            paths: None,
            mailmap: None,
            diff_limit: None,
            line_log: None,
            missing: None,
            compact: None,
        },
        opts.walk.clone(),
    );
    for (id, negative, side) in &resolved.commits {
        walk.push_side(id, *negative, *side).map_err(walk_error)?;
    }
    let hexlen = repo.objects.hash_kind().hex_len();
    let abbrev_len = match opts.abbrev {
        Abbrev::Default => repo.resolver.default_abbrev(),
        Abbrev::Digits(n) => n.min(hexlen),
        Abbrev::Full => hexlen,
    };
    let pretty = Pretty::User {
        format: Vec::new(),
        terminator: true,
    };
    let user = if formats.is_empty() {
        None
    } else {
        Some(user_settings(&repo, &opts, &pretty, Command::Log)?)
    };
    let p = Printer {
        repo: &repo,
        cmd: Command::Log,
        opts: &opts,
        abbrev_len,
        style: Style {
            mailmap: None,
            pretty,
            date_mode: opts.date_mode.clone(),
            date_ctx: DateContext::from_env(),
            commit_color: None,
            zero: false,
            tab_width: None,
            highlight: None,
        },
        decorations: user
            .as_ref()
            .map(|_| decorate::load(&repo, &opts.decorate_filter)),
        user,
        decorate: false,
        deco_colors: None,
        notes: if formats.is_empty() || opts.notes.show == Some(false) {
            None
        } else {
            Some(load_notes(&repo, &opts.notes)?)
        },
        notes_shown: false,
        sources: None,
        encoding: recode::output_encoding(repo.config),
        out: Vec::new(),
        sink: None,
        first: true,
        dist: None,
        deco_only: false,
        graph: None,
        ended_line: true,
        child_shown: std::collections::HashSet::new(),
        done_shown: std::collections::HashSet::new(),
        neg_tips: Vec::new(),
        neg_ancestors: std::cell::RefCell::new(None),
        sym_tips: Vec::new(),
        sym_ancestors: std::cell::RefCell::new(None),
        follow: None,
        line_log: None,
        line_paths: std::cell::RefCell::new(None),
        next: None,
        reflog: None,
        line_start: true,
        diff: None,
        store: None,
        usage: None,
        // `%G` placeholders check signatures.
        signing: if formats.iter().any(|f| f.windows(2).any(|w| w == b"%G")) {
            Some(crate::signing::Settings::from_config(repo.config)?)
        } else {
            None
        },
        show_signature: false,
        signature_colors: None,
        signature_cache: std::cell::RefCell::new(None),
        compact: None,
    };
    let mut items = Vec::new();
    while let Some(s) = walk.next_shown().map_err(|id| walk_die(&walk, id))? {
        let (commit, _) = p.read_shown(&s.id).ok_or_else(|| walk_error(s.id))?;
        let mut expanded = Vec::with_capacity(formats.len());
        if let Some(settings) = &p.user {
            let parents = match walk.parents(&s.id) {
                Some(found) => found.to_vec(),
                None => repo.parents(&s.id, &commit),
            };
            let mark = if s.boundary {
                b'-'
            } else if s.same {
                b'='
            } else if s.side == Some(Side::Left) {
                b'<'
            } else {
                b'>'
            };
            let item = Item {
                id: &s.id,
                commit: &commit,
                parents: &parents,
                mark,
                source: None,
                column: 0,
                reflog: None,
            };
            for fmt in formats {
                let text = userformat::expand(fmt, settings, &item, &FormatLookup { p: &p })
                    .map_err(|_| Die::Fatal(msg::UNABLE_TO_PARSE_PRETTY.to_string()))?;
                expanded.push(text);
            }
        }
        items.push(LogItem { commit, expanded });
    }
    Ok((items, mailmap::Mailmap::load(&repo)))
}

/// See [`sequencer_commits`].
pub struct SequencerCommits {
    pub commits: Vec<ObjectId>,
    pub other: Vec<(Vec<u8>, ObjectKind)>,
}

/// How commits are printed.
struct Printer<'r, 'a> {
    repo: &'r Repo<'a>,
    cmd: Command,
    opts: &'r Options,
    abbrev_len: usize,
    style: Style,
    /// The settings of user formats.
    user: Option<Settings>,
    decorations: Option<Decorations>,
    /// `--decorate` for the built-in formats.
    decorate: bool,
    /// Colours of decorations in built-in formats.
    deco_colors: Option<Colors>,
    /// The notes for `%N` and the built-in formats.
    notes: Option<crate::notes::Display>,
    /// The built-in formats show notes.
    notes_shown: bool,
    /// `%S`: the revision each commit was reached from (log only).
    sources: Option<HashMap<ObjectId, String>>,
    /// `i18n.logOutputEncoding` (else `i18n.commitEncoding`, UTF-8).
    encoding: Vec<u8>,
    out: Vec<u8>,
    /// `--output=<file>`: where the output goes instead of stdout.
    sink: Option<std::fs::File>,
    first: bool,
    /// `--bisect-all`: the distance shown with the decorations.
    dist: Option<i64>,
    /// `--bisect-all` without a distance: only the decorations.
    deco_only: bool,
    /// `--graph`.
    graph: Option<graph::Graph>,
    /// The last entry ended with a newline (then the separator before the
    /// next one gets a line of the graph).
    ended_line: bool,
    /// The commit shown after the current one (for the graph).
    next: Option<graph::Next>,
    /// Diff output after every commit (`-p`, `--stat`, ...).
    diff: Option<LogDiff>,
    /// `-L`: the line log, and the paths of the commit being shown.
    line_log: Option<std::rc::Rc<line_log::LineLog>>,
    line_paths: std::cell::RefCell<Option<rgit_pathspec::Pathspec>>,
    /// `--follow`: the path the commit being shown is followed by, and
    /// the path its parent had the file at when it was renamed or copied.
    follow: Option<(Vec<u8>, Option<Vec<u8>>)>,
    /// `--boundary`: parents of the commits shown so far (boundary
    /// commits are drawn with those of their parents).
    child_shown: std::collections::HashSet<ObjectId>,
    /// `--boundary`: the commits taken from the walk so far.
    done_shown: std::collections::HashSet<ObjectId>,
    /// The excluded revisions (`^rev`, `a..b`).
    neg_tips: Vec<ObjectId>,
    /// Everything reachable from `neg_tips`, once something asked.
    neg_ancestors: std::cell::RefCell<Option<std::collections::HashSet<ObjectId>>>,
    /// The tips of a symmetric difference (`a...b`), whose merge bases were
    /// looked at together with everything above them.
    sym_tips: Vec<ObjectId>,
    /// Everything reachable from `sym_tips`, once something asked.
    sym_ancestors: std::cell::RefCell<Option<std::collections::HashSet<ObjectId>>>,
    /// The object store, for `--unpacked` and `--disk-usage`.
    store: Option<crate::repo_objects::Repo>,
    /// `--disk-usage`: the bytes of the objects selected so far.
    usage: Option<u64>,
    /// The `gpg.*` settings, when signatures are shown or formatted.
    signing: Option<crate::signing::Settings>,
    /// `--show-signature` (`log.showSignature`).
    show_signature: bool,
    /// The colours of good and bad signatures (when colouring).
    signature_colors: Option<(String, String)>,
    /// The last signature check (`%G?` and friends ask repeatedly).
    signature_cache: std::cell::RefCell<Option<(ObjectId, std::rc::Rc<Check>)>>,
    /// The commits the walk kept for showing ([`Compact`]).
    compact: Option<Compact>,
    /// `-g`: the reflog entry of the commit being shown.
    reflog: Option<userformat::ReflogInfo>,
    /// `--line-prefix`: the output written so far ends a line.
    line_start: bool,
}

/// The `reference` format.
const REFERENCE: &[u8] = b"%C(auto)%h (%s, %ad)";

/// Lookups of the user format placeholders.
struct FormatLookup<'p, 'r, 'a> {
    p: &'p Printer<'r, 'a>,
}

impl Lookup for FormatLookup<'_, '_, '_> {
    fn abbrev(&self, id: &ObjectId) -> String {
        self.p.repo.abbrev(id, self.p.abbrev_len)
    }

    fn decoration(&self, id: &ObjectId, parts: &Parts, colors: Option<&Colors>) -> Vec<u8> {
        match &self.p.decorations {
            Some(d) => d.format(id, parts, colors),
            None => Vec::new(),
        }
    }

    fn notes(&self, id: &ObjectId) -> Option<Vec<u8>> {
        self.p.notes.as_ref()?.raw(self.p.repo.objects.odb(), id)
    }

    fn signature(&self, id: &ObjectId, commit: &rgit_object::Commit) -> std::rc::Rc<Check> {
        self.p.signature_check(id, &commit.serialize())
    }

    fn describe(&self, id: &ObjectId, request: &userformat::DescribeRequest, out: &mut Vec<u8>) {
        describe_child(id, &request.args, out);
    }
}

/// `%(describe[:<options>])`: the output of `git describe` for `id`, as
/// git runs it (a child process; empty when it fails, its errors are not
/// shown).
fn describe_child(id: &ObjectId, args: &[String], out: &mut Vec<u8>) {
    use crate::argv::CommandArgs as _;
    let Ok(exe) = rgit_fs::spawn::self_exe() else {
        return;
    };
    let output = std::process::Command::new(exe)
        .raw_arg("describe")
        .raw_args(args)
        .raw_arg(id.to_hex())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    if let Ok(o) = output {
        if o.status.success() {
            out.extend_from_slice(o.stdout.trim_ascii_end());
        }
    }
}

/// The notes refs `opts` select (see [`crate::notes::Display`]).
fn load_notes(
    repo: &Repo<'_>,
    opts: &crate::notes::DisplayOptions,
) -> Result<crate::notes::Display, Die> {
    let store = crate::refs_support::ref_store(repo.setup, repo.config);
    crate::notes::Display::load(opts, repo.config, &store, repo.objects.odb())
}

impl Printer<'_, '_> {
    /// The signature check of commit `id` (raw object `raw`), cached for
    /// the placeholders of one commit.
    fn signature_check(&self, id: &ObjectId, raw: &[u8]) -> std::rc::Rc<Check> {
        if let Some((cached, c)) = &*self.signature_cache.borrow() {
            if cached == id {
                return c.clone();
            }
        }
        let check = match (
            &self.signing,
            verify::commit_signature(self.repo.objects.hash_kind(), raw),
        ) {
            (Some(settings), Some((payload, sig))) => verify::check(settings, &payload, &sig),
            _ => Check::default(),
        };
        let check = std::rc::Rc::new(check);
        *self.signature_cache.borrow_mut() = Some((*id, check.clone()));
        check
    }

    /// The `--show-signature` lines of commit `id`: the check of its own
    /// signature and of the signed tags it merged (`mergetag`).
    fn signature_block(&self, id: &ObjectId, commit: &rgit_object::Commit, raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.show_signature {
            return out;
        }
        let Some(settings) = &self.signing else {
            return out;
        };
        let min = settings.min_trust_or(crate::signing::Trust::Undefined);
        let color = |good: bool| {
            self.signature_colors
                .as_ref()
                .map(|(g, b)| if good { g.as_str() } else { b.as_str() })
        };
        let mut parents = None;
        for tag in commit.mergetags() {
            let mut data = tag.to_vec();
            if !data.ends_with(b"\n") {
                data.push(b'\n');
            }
            let parsed = rgit_object::Tag::parse(self.repo.objects.hash_kind(), &data).ok();
            let name = parsed
                .as_ref()
                .and_then(|t| t.name().map(|n| String::from_utf8_lossy(n).into_owned()))
                .unwrap_or_default();
            let object = parsed.as_ref().and_then(|t| t.object().ok());
            let parents = parents.get_or_insert_with(|| self.repo.parents(id, commit));
            // The usual merge of a tag names the second of two parents; a
            // shallow clone or a graft can hide the merged commit.
            let at = object.map(|o| parents.iter().position(|p| *p == o));
            let mut text = match (object, at) {
                (Some(o), Some(None)) => {
                    crate::messages::signing::tag_names_non_parent(&name, &o.to_hex())
                }
                (_, Some(Some(n))) if !(n == 1 && parents.len() == 2) => {
                    crate::messages::signing::parent_tagged(n + 1, &name)
                }
                _ => crate::messages::signing::merged_tag(&name),
            }
            .into_bytes();
            text.push(b'\n');
            let good = match verify::tag_signature(&data) {
                Some((payload, sig)) => {
                    let c = verify::check(settings, &payload, &sig);
                    if c.not_run {
                        text.extend_from_slice(
                            crate::messages::signing::NO_SIGNATURE_SHOWN.as_bytes(),
                        );
                        text.push(b'\n');
                    }
                    text.extend_from_slice(&c.output);
                    c.good(min)
                }
                None => false,
            };
            verify::show_lines(&text, color(good), &mut out);
        }
        if verify::commit_signature(self.repo.objects.hash_kind(), raw).is_some() {
            let c = self.signature_check(id, raw);
            verify::show_lines(&c.output, color(c.good(min)), &mut out);
        }
        out
    }

    /// `--source` / `%S`: the revision `id` was reached from; its parents
    /// inherit it unless they already have one.
    fn source_of(
        &mut self,
        id: &ObjectId,
        parents: &[ObjectId],
        hand_down: bool,
    ) -> Option<String> {
        let map = self.sources.as_mut()?;
        let source = map.get(id).cloned()?;
        let take = if !hand_down {
            0
        } else if self.opts.walk.first_parent {
            1
        } else {
            parents.len()
        };
        for p in parents.iter().take(take) {
            map.entry(*p).or_insert_with(|| source.clone());
        }
        Some(source)
    }

    fn name(&self, id: &ObjectId, abbreviate: bool) -> String {
        if abbreviate {
            self.repo.abbrev(id, self.abbrev_len)
        } else {
            id.to_hex()
        }
    }

    /// The mark before a commit name: `-` for boundary commits, `<`/`>`
    /// with `--left-right`, `=`/`+` with `--cherry-mark`.
    fn mark(&self, s: &Shown) -> &'static str {
        if s.boundary {
            "-"
        } else if self.opts.walk.cherry_mark && s.same {
            "="
        } else if self.opts.left_right {
            if s.side == Some(Side::Left) { "<" } else { ">" }
        } else if self.opts.walk.cherry_mark {
            "+"
        } else {
            ""
        }
    }

    /// `--unpacked` leaves out `id`, or `--disk-usage` counts it instead
    /// of showing it.
    fn diverted(&mut self, id: &ObjectId) -> bool {
        let Some(store) = &self.store else {
            return false;
        };
        if self.opts.unpacked
            && matches!(
                store.locate(id),
                Some(crate::repo_objects::Location::Packed(..))
            )
        {
            return true;
        }
        if self.opts.no_kept && store.in_kept_pack(id) {
            return true;
        }
        if let Some(total) = &mut self.usage {
            *total += store.disk_size(id);
            return true;
        }
        false
    }

    /// `--disk-usage`: the total, in bytes or (`=human`) larger units.
    fn finish_usage(&mut self) {
        let Some(total) = self.usage else {
            return;
        };
        let text = if self.opts.disk_usage == Some(true) {
            human_size(total)
        } else {
            total.to_string()
        };
        self.out.extend_from_slice(text.as_bytes());
        self.out.push(b'\n');
    }

    fn commit<S: CommitSource<Error = ObjectId>>(
        &mut self,
        walk: &Walk<S>,
        s: &Shown,
    ) -> Result<(), Die> {
        match self.separate_diffs(&s.id)? {
            Some(parts) => {
                // `-m`: an entry for every parent that differs.
                for (i, (parent, diff)) in parts.into_iter().enumerate() {
                    self.commit_entry(walk, s, Some((parent, i > 0)), Some(diff))?;
                }
                Ok(())
            }
            None => self.commit_entry(walk, s, None, None),
        }
    }

    /// One entry of commit `s`: its header and its diff (`diff`, else
    /// computed). `from`: the parent the diff is against with `-m`
    /// (shown as `(from <parent>)`), and whether an entry of the same
    /// commit came before (then the graph is not advanced).
    fn commit_entry<S: CommitSource<Error = ObjectId>>(
        &mut self,
        walk: &Walk<S>,
        s: &Shown,
        from: Option<(ObjectId, bool)>,
        diff: Option<Vec<u8>>,
    ) -> Result<(), Die> {
        let walk_error = |id: ObjectId| Die::Fatal(msg::bad_object(&id.to_hex()));
        let id = s.id;
        if !s.boundary && self.diverted(&id) {
            return Ok(());
        }
        let opts = self.opts;
        let was_first = self.first;
        let start = self.out.len();
        let again = from.is_some_and(|(_, again)| again);
        if self.graph.is_some() && !again {
            let (parents, any) = self.graph_parents_split(walk, &id, s.boundary);
            let mark = self.graph_mark(s);
            if let Some(g) = &mut self.graph {
                g.set_hidden_parents(any && parents.is_empty());
                g.update(id, parents, mark.as_bytes(), self.next);
            }
        }
        let mark = if self.graph.is_some() {
            ""
        } else {
            self.mark(s)
        };
        let mut line = Vec::new();
        if opts.timestamp {
            line.extend_from_slice(format!("{} ", walk.time(&id).unwrap_or(0)).as_bytes());
        }
        let related: Vec<ObjectId> = if opts.parents && self.reflog.is_some() {
            // A reflog walk shows the true parents.
            match self.repo.read_commit(&id) {
                Some((c, _)) => self.repo.parents(&id, &c),
                None => Vec::new(),
            }
        } else if opts.parents {
            walk.parents(&id).unwrap_or_default().to_vec()
        } else if opts.children {
            walk.children(&id).to_vec()
        } else {
            Vec::new()
        };
        match opts.pretty {
            None if self.cmd == Command::RevList && opts.zero => {
                // `-z`: NUL-terminated fields; the boundary mark is a field
                // of its own after the name (the parents follow it).
                line.extend_from_slice(self.name(&id, opts.abbrev_commit).as_bytes());
                if s.boundary {
                    line.extend_from_slice(b"\0boundary=yes");
                }
                for p in &related {
                    line.push(b' ');
                    line.extend_from_slice(p.to_hex().as_bytes());
                }
                line.push(0);
                self.out.extend_from_slice(&line);
            }
            None => {
                line.extend_from_slice(mark.as_bytes());
                line.extend_from_slice(self.name(&id, opts.abbrev_commit).as_bytes());
                for p in &related {
                    line.push(b' ');
                    // rev-list abbreviates only the commit itself.
                    line.extend_from_slice(p.to_hex().as_bytes());
                }
                // The distance follows the parents.
                if let Some(d) = self.dist_decoration(&id) {
                    line.extend_from_slice(&d);
                }
                line.push(b'\n');
                self.out.extend_from_slice(&line);
                if opts.header {
                    let (_, raw) = self.repo.read_commit(&id).ok_or_else(|| walk_error(id))?;
                    write_header(&mut self.out, &raw);
                }
            }
            Some(Pretty::User { .. } | Pretty::Reference) => {
                let (commit, _) = self.read_shown(&id).ok_or_else(|| walk_error(id))?;
                self.user_entry(walk, s, &commit, &related, line)?;
            }
            Some(_) => {
                let (commit, raw) = self.read_shown(&id).ok_or_else(|| walk_error(id))?;
                // The `Merge:` line of the multi-line formats (abbreviating
                // costs an index search per parent).
                let merge_line = !matches!(
                    self.style.pretty,
                    Pretty::Oneline | Pretty::Raw | Pretty::Email | Pretty::Mboxrd
                );
                // The parents: for the `Merge:` line and `--source`.
                let parents = if merge_line || opts.source {
                    self.repo.parents(&id, &commit)
                } else {
                    Vec::new()
                };
                let mut shown: Vec<String> = related
                    .iter()
                    .map(|p| self.name(p, opts.abbrev_commit))
                    .collect();
                if let Some((parent, _)) = from {
                    // `-m`: the parent of this entry's diff, after the
                    // parents.
                    shown.push(format!("(from {})", self.name(&parent, opts.abbrev_commit)));
                }
                let merge: Vec<String> = if merge_line && parents.len() > 1 {
                    parents.iter().map(|p| self.name(p, true)).collect()
                } else {
                    Vec::new()
                };
                let base = self.name(&id, opts.abbrev_commit);
                let source = if opts.source && !(s.boundary && walk.is_unreached(&id)) {
                    self.source_of(&id, &parents, !s.boundary)
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let commit_name = match (self.cmd, mark) {
                    (_, "") => base,
                    (Command::Log, m) => format!("{m} {base}"),
                    (Command::RevList, m) => format!("{m}{base}"),
                };
                let commit_name = if line.is_empty() {
                    commit_name
                } else {
                    let ts = String::from_utf8(line).unwrap_or_default();
                    format!("{ts}{commit_name}")
                };
                let decoration = match (&self.decorations, self.decorate) {
                    _ if self.dist.is_some() || self.deco_only => {
                        self.dist_decoration(&id).unwrap_or_default()
                    }
                    // Few commits have one: the parts are set up for those.
                    (Some(d), true) if d.contains(&id) => {
                        d.format(&id, &Parts::default(), self.deco_colors.as_ref())
                    }
                    _ => Vec::new(),
                };
                let signature = self.signature_block(&id, &commit, &raw);
                let mut notes = match &self.notes {
                    Some(n) if self.notes_shown => n.formatted(self.repo.objects.odb(), &id),
                    _ => Vec::new(),
                };
                if !notes.is_empty() && matches!(self.style.pretty, Pretty::Email | Pretty::Mboxrd)
                {
                    // In mails the notes follow a `---` line; git writes
                    // it for the first entry and when diffs are shown,
                    // else an empty line.
                    let sep: &[u8] = if self.first || self.diff.is_some() {
                        b"---\n"
                    } else {
                        b"\n"
                    };
                    notes.splice(0..0, sep.iter().copied());
                }
                let entry = Entry {
                    notes: &notes,
                    name: &commit_name,
                    source: &source,
                    shown_parents: &shown,
                    merge_parents: &merge,
                    commit: &commit,
                    raw: &raw,
                    decoration: &decoration,
                    signature: &signature,
                    reflog: self.reflog.as_ref(),
                    as_mail: self.cmd == Command::Log,
                    // Only the mail formats show it.
                    full_id: match self.style.pretty {
                        Pretty::Email | Pretty::Mboxrd => id.to_hex(),
                        _ => String::new(),
                    },
                };
                if self.cmd == Command::RevList {
                    // rev-list ends every multi-line entry with an empty line
                    // instead of separating them.
                    pretty::write_entry(&mut self.out, &self.style, &entry, true);
                    if self.style.pretty != Pretty::Oneline {
                        self.out.push(b'\n');
                    }
                } else {
                    let first = self.first || self.graph.is_some();
                    pretty::write_entry(&mut self.out, &self.style, &entry, first);
                }
                self.first = false;
            }
        }
        let diff = match diff {
            Some(d) => d,
            None => self.commit_diff(&id)?,
        };
        if again && self.graph.is_some() {
            let text = self.out.split_off(start);
            self.emit_graph_again(&text, &diff);
        } else if self.graph.is_some() {
            let mut text = self.out.split_off(start);
            // Entries are separated (multi-line formats, `format:`) or
            // terminated (one-line formats, `tformat:`); the terminator is
            // written after the graph.
            let (separated, terminated) = match &self.style.pretty {
                _ if self.cmd == Command::RevList || opts.pretty.is_none() => {
                    text.pop();
                    (false, true)
                }
                Pretty::Oneline => {
                    text.pop();
                    (false, true)
                }
                Pretty::Reference => (false, true),
                Pretty::User { terminator, .. } => (!terminator, *terminator),
                _ => (true, false),
            };
            self.emit_graph(&text, separated && !was_first, terminated, &diff);
        } else if self.nul_after_diff(&diff) {
            // `log -z --pretty=tformat:...` with a diff: git terminates
            // the entry with the NUL before the diff (t4205, a known
            // breakage); rgit.correctness=strict terminates it after.
            self.out.pop();
            self.out.extend_from_slice(&diff);
            self.out.push(0);
        } else {
            self.out.extend_from_slice(&diff);
        }
        self.flush_if_full();
        Ok(())
    }

    /// The parents of `id` that the graph draws: those that are shown
    /// (all of them with `--boundary`, only the first with
    /// `--first-parent`), and whether the commit has parents at all that
    /// the graph would draw without `--first-parent`.
    fn graph_parents_split<S: CommitSource<Error = ObjectId>>(
        &self,
        walk: &Walk<S>,
        id: &ObjectId,
        is_boundary: bool,
    ) -> (Vec<ObjectId>, bool) {
        let all = match walk.parents(id) {
            Some(p) => p.to_vec(),
            None => Vec::new(),
        };
        // With `--boundary` the excluded parents of a shown commit are
        // shown as boundary commits. The parents of an excluded (boundary)
        // commit are excluded too; they are drawn when they are shown as
        // boundary commits.
        let excluded = is_boundary || walk.is_uninteresting(id);
        // A first-parent walk never looks at the parents of a commit it
        // reaches only as the second parent of a shown commit: such a
        // boundary commit has no edges. The commits below an excluded
        // revision were looked at.
        let parsed = walk.is_uninteresting(id)
            || (!self.neg_tips.is_empty() && self.reaches_excluded(id))
            || (!self.sym_tips.is_empty() && self.reaches(&self.sym_ancestors, &self.sym_tips, id));
        let boundary = walk.options().boundary;
        let first_parent = self.opts.walk.first_parent;
        let shown = |p: &ObjectId| {
            if excluded {
                if first_parent {
                    // The first parent of a boundary commit of a
                    // first-parent walk: drawn when a shown commit leads
                    // to it, or when it is not reachable from an excluded
                    // revision (and not shown before).
                    parsed
                        && !self.done_shown.contains(p)
                        && (self.child_shown.contains(p)
                            || (!self.neg_tips.is_empty() && !self.reaches_excluded(p)))
                } else {
                    boundary && self.child_shown.contains(p)
                }
            } else {
                boundary || !walk.is_uninteresting(p)
            }
        };
        let mut out: Vec<ObjectId> = Vec::new();
        let mut any = false;
        for (i, p) in all.into_iter().enumerate() {
            if shown(&p) && self.graph_shows(&p) {
                any = true;
                if i == 0 || !self.opts.walk.first_parent {
                    out.push(p);
                }
            }
        }
        (out, any)
    }

    /// `id` is reachable from an excluded revision.
    fn reaches_excluded(&self, id: &ObjectId) -> bool {
        self.reaches(&self.neg_ancestors, &self.neg_tips, id)
    }

    /// `id` is reachable from one of `tips` (`cache` holds everything
    /// reachable once it was worked out).
    fn reaches(
        &self,
        cache: &std::cell::RefCell<Option<std::collections::HashSet<ObjectId>>>,
        tips: &[ObjectId],
        id: &ObjectId,
    ) -> bool {
        let mut cache = cache.borrow_mut();
        let set = cache.get_or_insert_with(|| {
            let mut seen = std::collections::HashSet::new();
            let mut stack = tips.to_vec();
            while let Some(c) = stack.pop() {
                if !seen.insert(c) {
                    continue;
                }
                if let Some((commit, _)) = self.repo.read_commit(&c) {
                    stack.extend(self.repo.parents(&c, &commit));
                }
            }
            seen
        });
        set.contains(id)
    }

    /// Commit `id` passes the filters of the walk (`--grep`, `--author`,
    /// `--merges`, ...), so it is shown when it is reached.
    fn graph_shows(&self, id: &ObjectId) -> bool {
        let w = &self.opts.walk;
        let filtered =
            !self.opts.grep.is_empty() || w.min_parents.is_some() || w.max_parents.is_some();
        if !filtered {
            return true;
        }
        let Some((commit, raw)) = self.repo.read_commit(id) else {
            return true;
        };
        let n = self.repo.parents(id, &commit).len();
        if w.min_parents.is_some_and(|m| n < m) || w.max_parents.is_some_and(|m| n > m) {
            return false;
        }
        if self.opts.grep.is_empty() {
            return true;
        }
        let raw = recode::for_grep(&raw, &self.encoding);
        CommitGrep::new(&self.opts.grep).is_ok_and(|g| g.matches(&raw))
    }

    /// The diff output after commit `id`, with the line that separates it
    /// from the message (`---` when a stat comes before the patch).
    fn commit_diff(&self, id: &ObjectId) -> Result<Vec<u8>, Die> {
        let Some(d) = &self.diff else {
            return Ok(Vec::new());
        };
        let walk_error = || Die::Fatal(msg::bad_object(&id.to_hex()));
        let (commit, _) = self.repo.read_commit(id).ok_or_else(walk_error)?;
        let parents = self.repo.parents(id, &commit);
        let tree = commit.tree().map_err(|_| walk_error())?;
        if d.merges_only && parents.len() < 2 {
            return Ok(Vec::new());
        }
        if let Some(l) = &self.line_log {
            return self.line_log_diff(d, l, id, &parents, &tree, walk_error);
        }
        let old = match parents.len() {
            0 if !d.show_root => return Ok(Vec::new()),
            0 => None,
            1 => Some(parents[0]),
            _ => match d.merges {
                // `-m` where no parent differs: nothing.
                MergeDiff::Off | MergeDiff::Separate => return Ok(Vec::new()),
                MergeDiff::FirstParent => Some(parents[0]),
                MergeDiff::Combined | MergeDiff::Dense
                    if d.formats.patch
                        || d.formats.raw
                        || d.formats.name_only
                        || d.formats.name_status =>
                {
                    return self.combined_diff(d, &parents, &tree, walk_error);
                }
                // Other formats compare with the first parent; the
                // statistics are separated even from a one-line entry.
                MergeDiff::Combined | MergeDiff::Dense => {
                    let first = Some(parents[0]);
                    let mut bytes = self.diff_against(d, first, &tree, walk_error)?;
                    let f = d.formats;
                    if self.style.pretty == Pretty::Oneline
                        && self.cmd != Command::RevList
                        && (f.stat || f.numstat || f.shortstat || f.summary || f.dirstat || f.check)
                        && self.has_changes(d, first, &tree, walk_error)?
                    {
                        bytes.insert(0, b'\n');
                    }
                    // The line after the entry is there even when that
                    // diff is empty (a diff limit can empty it).
                    if bytes.is_empty() && !self.empty_format() {
                        bytes.push(if self.opts.zero { 0 } else { b'\n' });
                    }
                    return Ok(bytes);
                }
                MergeDiff::Remerge => return self.remerge_diff(d, id, &parents, &tree),
            },
        };
        self.diff_against(d, old, &tree, walk_error)
    }

    /// `-L`: the range-limited patches of commit `id` (merges have none),
    /// and the other formats limited to the tracked files.
    fn line_log_diff(
        &self,
        d: &LogDiff,
        l: &line_log::LineLog,
        id: &ObjectId,
        parents: &[ObjectId],
        tree: &ObjectId,
        walk_error: impl Fn() -> Die,
    ) -> Result<Vec<u8>, Die> {
        if parents.len() > 1 {
            return Ok(Vec::new());
        }
        let oneline = self.style.pretty == Pretty::Oneline || self.empty_format();
        if d.formats.patch && l.patches(id).is_empty() && !oneline {
            // A commit whose changes the whitespace options hide.
            return Ok(b"\n".to_vec());
        }
        let mut bytes = Vec::new();
        let other = crate::diff::options::Formats {
            patch: false,
            ..d.formats
        };
        let paths = l.paths(id);
        if other.any() && !paths.is_empty() {
            let items: Vec<Vec<u8>> = paths
                .iter()
                .map(|p| [b":(top,literal)".as_slice(), p].concat())
                .collect();
            let ps = rgit_pathspec::Pathspec::parse(items, &rgit_pathspec::ParseOptions::default())
                .map_err(|e| Die::from_error(&e))?;
            *self.line_paths.borrow_mut() = Some(ps);
            let r = self.render_diff(d, parents.first().copied(), tree, other, &walk_error);
            *self.line_paths.borrow_mut() = None;
            bytes = r?;
        }
        if d.formats.patch && !l.patches(id).is_empty() {
            if !bytes.is_empty() {
                bytes.push(b'\n');
            }
            let o = &d.opts;
            let (src, dst): (&[u8], &[u8]) = if o.no_prefix {
                (b"", b"")
            } else {
                (
                    o.src_prefix.as_deref().unwrap_or(b"a/"),
                    o.dst_prefix.as_deref().unwrap_or(b"b/"),
                )
            };
            let len = if o.full_index {
                usize::MAX
            } else {
                match o.abbrev {
                    Some(Some(0)) => usize::MAX,
                    Some(Some(n)) => n.max(4),
                    _ => self.abbrev_len,
                }
            };
            let abbrev = |x: &ObjectId| self.repo.abbrev(x, len);
            let null = abbrev(&ObjectId::null(self.repo.objects.hash_kind()));
            let render = line_log::Render {
                src_prefix: src,
                dst_prefix: dst,
                abbrev: &abbrev,
                null,
                reverse: o.reverse,
            };
            let patches = l.patches(id);
            let plains = line_log::write(patches, &render);
            // Word diff, colours and indicators as for other patches.
            let mut out = crate::diff::output::Output::new(
                Some(&d.repo),
                d.repo.hash,
                &d.opts,
                d.formats,
                !self.opts.plumbing,
            )?;
            // The printer prefixes every line (`--line-prefix`).
            out.line_prefix = None;
            out.set_color(&d.opts)?;
            let contents = |e: Option<&ObjectId>| -> Vec<u8> {
                e.and_then(|id| self.repo.objects.read(id).ok().flatten())
                    .map(|(_, data)| data)
                    .unwrap_or_default()
            };
            let items: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = plains
                .into_iter()
                .zip(patches)
                .map(|(plain, p)| {
                    let old = contents(p.old.as_ref().map(|e| &e.id));
                    let new = contents(Some(&p.new.id));
                    if o.reverse {
                        (plain, new, old)
                    } else {
                        (plain, old, new)
                    }
                })
                .collect();
            bytes.extend_from_slice(&out.decorate(&items));
        }
        if bytes.is_empty() {
            return Ok(bytes);
        }
        let mut text = Vec::new();
        if !oneline {
            text.push(b'\n');
        }
        text.extend_from_slice(&bytes);
        Ok(text)
    }

    /// `-m`: the diff of merge `id` against each of its parents, for the
    /// parents it differs from; `None` when `-m` does not apply.
    #[allow(clippy::type_complexity)]
    fn separate_diffs(&self, id: &ObjectId) -> Result<Option<Vec<(ObjectId, Vec<u8>)>>, Die> {
        let Some(d) = &self.diff else {
            return Ok(None);
        };
        if d.merges != MergeDiff::Separate {
            return Ok(None);
        }
        let walk_error = || Die::Fatal(msg::bad_object(&id.to_hex()));
        let (commit, _) = self.repo.read_commit(id).ok_or_else(walk_error)?;
        let parents = self.repo.parents(id, &commit);
        if parents.len() < 2 {
            return Ok(None);
        }
        let tree = commit.tree().map_err(|_| walk_error())?;
        let mut parts = Vec::new();
        for p in parents {
            if let Some(limit) = &d.limit {
                let old = self.repo.tree_of(&p).ok_or_else(walk_error)?;
                if !limit.keeps_diff(Some(old), &tree)? {
                    continue;
                }
                parts.push((p, self.diff_against(d, Some(p), &tree, walk_error)?));
                continue;
            }
            let bytes = self.diff_against(d, Some(p), &tree, walk_error)?;
            if !bytes.is_empty() {
                parts.push((p, bytes));
            }
        }
        Ok((!parts.is_empty()).then_some(parts))
    }

    /// The diff of `tree` against the tree of commit `old` (none: the
    /// empty tree), with the line that separates it from the message.
    fn diff_against(
        &self,
        d: &LogDiff,
        old: Option<ObjectId>,
        tree: &ObjectId,
        walk_error: impl Fn() -> Die,
    ) -> Result<Vec<u8>, Die> {
        let bytes = self.render_diff(d, old, tree, d.formats, &walk_error)?;
        // An empty `--dirstat` (changes below its limit), `--check` (no
        // whitespace errors) or `--summary` alone (plain modifications)
        // still separates.
        let others = crate::diff::options::Formats {
            summary: false,
            ..d.formats
        };
        let quiet = d.formats.dirstat || d.formats.check || (d.formats.summary && !others.any());
        if bytes.is_empty() && !(quiet && self.has_changes(d, old, tree, &walk_error)?) {
            return Ok(bytes);
        }
        let mut text = Vec::new();
        if self.style.pretty == Pretty::Oneline && self.cmd != Command::RevList
            || self.empty_format()
        {
            // Right after the one-line entry, or with no entry at all.
        } else if d.formats.stat && d.formats.patch {
            text.extend_from_slice(b"---\n");
        } else {
            text.push(b'\n');
        }
        text.extend_from_slice(&bytes);
        Ok(text)
    }

    /// Whether `tree` differs from the tree of commit `old` (none: the
    /// empty tree) in the paths the diff is limited to.
    fn has_changes(
        &self,
        d: &LogDiff,
        old: Option<ObjectId>,
        tree: &ObjectId,
        walk_error: impl Fn() -> Die,
    ) -> Result<bool, Die> {
        let names = crate::diff::options::Formats {
            name_only: true,
            ..Default::default()
        };
        Ok(!self
            .render_diff(d, old, tree, names, walk_error)?
            .is_empty())
    }

    /// The diff of `tree` against the tree of commit `old` (none: the
    /// empty tree) in `formats`.
    fn render_diff(
        &self,
        d: &LogDiff,
        old: Option<ObjectId>,
        tree: &ObjectId,
        formats: crate::diff::options::Formats,
        walk_error: impl Fn() -> Die,
    ) -> Result<Vec<u8>, Die> {
        let old_tree = match old {
            Some(p) => Some(self.repo.tree_of(&p).ok_or_else(walk_error)?),
            None => None,
        };
        // diff-tree recurses only when asked to (or for contents).
        let plumbing = self.opts.plumbing;
        let recursive = !plumbing
            || d.opts.recursive
            || d.opts.show_trees
            || d.formats.patch
            || d.formats.summary
            || d.formats.needs_content();
        // `--follow`: the diff of the followed path, with the file it was
        // renamed or copied from (found like `--find-copies-harder`).
        let follow = match &self.follow {
            Some((path, source)) => {
                let mut items = vec![[b":(top,literal)".as_slice(), path].concat()];
                items.extend(
                    source
                        .iter()
                        .map(|s| [b":(top,literal)".as_slice(), s].concat()),
                );
                let ps =
                    rgit_pathspec::Pathspec::parse(items, &rgit_pathspec::ParseOptions::default())
                        .map_err(|e| Die::from_error(&e))?;
                let mut opts = d.opts.clone();
                if source.is_some() {
                    // Even with `--no-renames`.
                    opts.copies_harder = true;
                    opts.detect = Some(rgit_diff::diffcore::Detect::Copies);
                }
                Some((ps, opts))
            }
            None => None,
        };
        let line_paths = self.line_paths.borrow();
        let (pathspec, diff_opts) = match (&follow, line_paths.as_ref()) {
            (Some((ps, opts)), _) => (ps, opts),
            (None, Some(ps)) => (ps, &d.opts),
            (None, None) => (&d.pathspec, &d.opts),
        };
        let mut w = crate::diff::collect::TreeDiff {
            repo: &d.repo,
            pathspec,
            recursive,
            show_trees: plumbing && d.opts.show_trees,
            max_depth: None,
            pairs: Vec::new(),
        };
        w.walk(old_tree.as_ref(), Some(tree), b"")?;
        // `--find-copies-harder` (`-C -C`): unmodified files are sources.
        if let (true, Some(old)) = (diff_opts.copies_harder, &old_tree) {
            let files = crate::diff::collect::tree_files(&d.repo, old, pathspec)?;
            w.pairs = crate::diff::collect::with_unmodified(std::mem::take(&mut w.pairs), files);
        }
        let mut out = crate::diff::output::Output::new(
            Some(&d.repo),
            d.repo.hash,
            diff_opts,
            formats,
            !plumbing,
        )?;
        // The printer prefixes every line (`--line-prefix`).
        out.line_prefix = None;
        // The program's output goes between the commits; like git, log
        // and show hand over blobs, never work tree files.
        out.capture_external = true;
        out.mark_external = self.graph.is_some();
        out.worktree_files = plumbing;
        // The terminal width for --stat leaves room for the graph.
        if let (Some(g), None) = (&self.graph, diff_opts.stat_width) {
            out.stat.width = out.stat.width.saturating_sub(g.text_width()).max(1);
        }
        // log and show run textconv filters unless told not to.
        out.textconv = d.opts.textconv.unwrap_or(!plumbing);
        out.set_color(&d.opts)?;
        let mut pairs = std::mem::take(&mut w.pairs);
        // Submodules set to `ignore=all` are left out, as in `diff`.
        crate::submodules::IgnoreRules::drop_ignored(
            &d.repo,
            &mut pairs,
            d.opts.ignore_submodules()?,
            !plumbing,
        )?;
        let (bytes, _) = out.render(pairs)?;
        Ok(bytes)
    }

    /// The entries are empty (`--format=`): no line separates the diff.
    fn empty_format(&self) -> bool {
        matches!(&self.style.pretty, Pretty::User { format, .. } if format.is_empty())
    }

    /// The combined diff (`-c`, `--cc`) of a merge with `parents` and
    /// tree `tree`: raw lines and/or the combined patch.
    fn combined_diff(
        &self,
        d: &LogDiff,
        parents: &[ObjectId],
        tree: &ObjectId,
        walk_error: impl Fn() -> Die,
    ) -> Result<Vec<u8>, Die> {
        let mut trees = Vec::new();
        for p in parents {
            trees.push(self.repo.tree_of(p).ok_or_else(&walk_error)?);
        }
        // Rename detection and the line diff options come from the
        // diff options.
        let mut out =
            crate::diff::output::Output::new(Some(&d.repo), d.repo.hash, &d.opts, d.formats, true)?;
        out.set_color(&d.opts)?;
        // The printer prefixes every line (`--line-prefix`).
        out.line_prefix = None;
        let files = crate::diff::combined::collect(
            &d.repo,
            &out,
            &d.pathspec,
            &trees,
            tree,
            d.opts.show_trees,
        )?;
        let style = crate::diff::combined::PathStyle {
            quote: d.repo.quote_path(),
            nul: d.opts.nul,
            all_paths: d.combined_all_paths,
        };
        let mut bytes = Vec::new();
        if d.formats.name_only || d.formats.name_status {
            crate::diff::combined::names(&files, d.formats.name_status, style, &mut bytes);
        } else {
            // The statistics compare with the first parent and come first.
            let statistics = crate::diff::options::Formats {
                raw: false,
                patch: false,
                name_only: false,
                name_status: false,
                check: false,
                ..d.formats
            };
            if statistics.any() {
                bytes = self.render_diff(d, Some(parents[0]), tree, statistics, &walk_error)?;
            }
            if d.formats.raw {
                // log and show abbreviate raw ids unless --full-index.
                let abbrev = match d.opts.abbrev {
                    _ if d.opts.full_index => None,
                    // diff-tree: full ids unless --abbrev.
                    None if self.opts.plumbing => None,
                    Some(Some(n)) => Some(n),
                    _ => Some(d.repo.default_abbrev()),
                };
                crate::diff::combined::raw(&d.repo, &files, abbrev, style, &mut bytes);
            }
            if d.formats.patch {
                let opts = crate::diff::combined::PatchOptions {
                    dense: d.merges == MergeDiff::Dense,
                    all_paths: d.combined_all_paths,
                    abbrev: d.repo.default_abbrev(),
                    quote: style.quote,
                    diff: &out.patch.diff,
                    output: Some(&out),
                };
                let mut patch = Vec::new();
                crate::diff::combined::patch(&d.repo, &files, &opts, &mut patch);
                // The line between the statistics and the patch is only
                // there when the patch is (t4066).
                if !patch.is_empty() && !bytes.is_empty() {
                    bytes.push(b'\n');
                }
                bytes.extend_from_slice(&patch);
            }
        }
        // Always separated from the entry, even a one-line one, and also
        // when the merge has no differences (by NUL with `-z`).
        let mut text = Vec::new();
        if !self.empty_format() {
            text.push(if self.opts.zero { 0 } else { b'\n' });
        }
        text.extend_from_slice(&bytes);
        Ok(text)
    }

    /// `--remerge-diff` (see [`crate::diff::remerge`]); merges of other
    /// than two parents get no diff.
    fn remerge_diff(
        &self,
        d: &LogDiff,
        _id: &ObjectId,
        parents: &[ObjectId],
        tree: &ObjectId,
    ) -> Result<Vec<u8>, Die> {
        let [ours, theirs] = parents else {
            return Ok(Vec::new());
        };
        let bytes = crate::diff::remerge::diff(
            &d.repo,
            &d.opts,
            d.formats,
            &d.pathspec,
            [ours, theirs],
            tree,
        )?;
        if bytes.is_empty() {
            return Ok(bytes);
        }
        let others = crate::diff::options::Formats {
            patch: false,
            ..d.formats
        };
        let mut text = Vec::new();
        if self.style.pretty == Pretty::Oneline || self.empty_format() {
            // Right after the one-line entry, or with no entry at all.
        } else if d.formats.patch && (others.stat || others.shortstat || others.numstat) {
            text.extend_from_slice(b"---\n");
        } else {
            text.push(b'\n');
        }
        text.extend_from_slice(&bytes);
        Ok(text)
    }

    /// Commit `s` takes its place in the drawing without being shown.
    fn skip_in_graph<S: CommitSource<Error = ObjectId>>(&mut self, walk: &Walk<S>, s: &Shown) {
        let (parents, any) = self.graph_parents_split(walk, &s.id, s.boundary);
        let mark = self.graph_mark(s);
        if let Some(g) = &mut self.graph {
            g.set_hidden_parents(any && parents.is_empty());
            g.update(s.id, parents, mark.as_bytes(), self.next);
        }
    }

    /// The character of a commit in the graph.
    fn graph_mark(&self, s: &Shown) -> &'static str {
        match self.mark(s) {
            "-" => "o",
            "" => "*",
            m => m,
        }
    }

    /// Write the text of one commit with the graph to its left: the lines
    /// of the drawing up to the commit's line, then every text line after
    /// the next line of the drawing, then the rest of the drawing.
    /// `separated`: entries are separated (not terminated), and this is
    /// not the first.
    fn emit_graph(&mut self, text: &[u8], separated: bool, terminated: bool, diff: &[u8]) {
        let Some(g) = self.graph.as_mut() else {
            return;
        };
        let end = if self.opts.zero { 0 } else { b'\n' };
        if separated {
            if self.ended_line && end == b'\n' {
                self.out.extend_from_slice(&g.padding_line());
            }
            self.out.push(end);
        }
        let (before, commit_line) = g.lines_to_commit();
        for l in before {
            self.out.extend_from_slice(&l);
            self.out.push(b'\n');
        }
        self.out.extend_from_slice(&commit_line);
        for (i, seg) in text.split_inclusive(|&b| b == b'\n').enumerate() {
            if i > 0 {
                self.out.extend_from_slice(&g.next_line());
            }
            self.out.extend_from_slice(seg);
        }
        let ended = text.is_empty() || text.ends_with(b"\n");
        while !g.finished() {
            if ended {
                self.out.extend_from_slice(&g.next_line());
                self.out.push(b'\n');
            } else {
                self.out.push(b'\n');
                self.out.extend_from_slice(&g.next_line());
            }
        }
        if terminated {
            if ended && end == b'\n' {
                self.out.extend_from_slice(&g.padding_line());
            }
            self.out.push(end);
        }
        if let Some(own_end) = graph_diff(&mut self.out, g, diff) {
            self.ended_line = own_end;
            return;
        }
        self.ended_line = ended;
    }

    /// Write a further entry of the commit just drawn (`-m`): every line
    /// after the next line of the drawing, after a separating line for
    /// multi-line formats.
    fn emit_graph_again(&mut self, text: &[u8], diff: &[u8]) {
        let Some(g) = self.graph.as_mut() else {
            return;
        };
        let separated = !matches!(
            self.style.pretty,
            Pretty::Oneline | Pretty::Reference | Pretty::User { .. }
        );
        if separated {
            self.out.extend_from_slice(&g.next_line());
            self.out.push(b'\n');
        }
        for line in text.split_inclusive(|&b| b == b'\n') {
            self.out.extend_from_slice(&g.next_line());
            self.out.extend_from_slice(line);
        }
        if !text.is_empty() && !text.ends_with(b"\n") {
            self.out.push(b'\n');
        }
        self.ended_line = match graph_diff(&mut self.out, g, diff) {
            Some(own_end) => own_end,
            None => text.is_empty() || text.ends_with(b"\n"),
        };
    }

    /// `--bisect-all`: the decorations of `id` followed by its distance,
    /// ` (tag: v1, dist=2)`.
    fn dist_decoration(&self, id: &ObjectId) -> Option<Vec<u8>> {
        let Some(dist) = self.dist else {
            if !self.deco_only {
                return None;
            }
            let parts = Parts {
                suffix: Vec::new(),
                ..Parts::default()
            };
            let mut out = self.decorations.as_ref()?.format(id, &parts, None);
            if out.is_empty() {
                return None;
            }
            out.push(b')');
            return Some(out);
        };
        let parts = Parts {
            suffix: Vec::new(),
            ..Parts::default()
        };
        let mut out = match &self.decorations {
            Some(d) => d.format(id, &parts, None),
            None => Vec::new(),
        };
        if out.is_empty() {
            out.extend_from_slice(b" (");
        } else {
            out.extend_from_slice(b", ");
        }
        out.extend_from_slice(format!("dist={dist})").as_bytes());
        Some(out)
    }

    /// Read commit `id` for showing, converted to the output encoding.
    fn read_shown(&self, id: &ObjectId) -> Option<(Commit, std::rc::Rc<[u8]>)> {
        let kept = self.compact.as_ref().and_then(|c| c.borrow_mut().take(id));
        let (commit, raw) = match kept {
            Some(raw) if !self.show_signature && self.reflog.is_none() => (
                Commit::parse(self.repo.objects.hash_kind(), &raw).ok()?,
                raw,
            ),
            _ => self.repo.read_commit(id)?,
        };
        let user_format = matches!(self.style.pretty, Pretty::User { .. });
        let converted = if user_format && commit.encoding().is_none() {
            // Converted after the expansion (see `user_entry`).
            None
        } else if user_format {
            recode::reencode_for_format(&raw, commit.encoding(), &self.encoding)
        } else {
            recode::reencode(&raw, commit.encoding(), &self.encoding)
        };
        match converted {
            Some(data) => {
                let converted = Commit::parse(self.repo.objects.hash_kind(), &data).ok()?;
                Some((converted, raw))
            }
            None => Some((commit, raw)),
        }
    }

    /// One commit in a user format.
    fn user_entry<S: CommitSource<Error = ObjectId>>(
        &mut self,
        walk: &Walk<S>,
        s: &Shown,
        commit: &Commit,
        related: &[ObjectId],
        prefix: Vec<u8>,
    ) -> Result<(), Die> {
        let (fmt, terminator): (&[u8], bool) = match &self.style.pretty {
            Pretty::User { format, terminator } => (format, *terminator),
            _ => (REFERENCE, true),
        };
        let fmt = fmt.to_vec();
        let parents = match walk.parents(&s.id) {
            Some(p) => p.to_vec(),
            None => self.repo.parents(&s.id, commit),
        };
        let mark = if s.boundary {
            b'-'
        } else if s.same {
            b'='
        } else if s.side == Some(Side::Left) {
            b'<'
        } else {
            b'>'
        };
        let source = match &mut self.sources {
            Some(_) if s.boundary && walk.is_unreached(&s.id) => None,
            Some(map) => {
                let source = map.get(&s.id).cloned();
                if let Some(src) = &source {
                    for p in &parents {
                        map.entry(*p).or_insert_with(|| src.clone());
                    }
                }
                source
            }
            None => None,
        };
        let item = Item {
            id: &s.id,
            commit,
            parents: &parents,
            mark,
            source: source.as_deref(),
            // The graph's part of the commit line counts for `%>|(...)`.
            column: layout::width(&prefix)
                + self
                    .graph
                    .as_ref()
                    .map_or(0, |g| layout::width(&g.clone().lines_to_commit().1)),
            reflog: self.reflog.as_ref(),
        };
        let settings = self.user.as_ref().expect("user format settings");
        let expanded = userformat::expand(&fmt, settings, &item, &FormatLookup { p: self })
            .map_err(|e| match e {
                BadColor::Spec(v) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "error: {}",
                        crate::messages::config::invalid_color(&v)
                    );
                    Die::Fatal(msg::UNABLE_TO_PARSE_PRETTY.to_string())
                }
                BadColor::TooWide(n) => Die::Fatal(msg::number_too_large(n)),
            })?;
        let expanded = recode::convert_expanded(&expanded, &self.encoding).unwrap_or(expanded);
        match self.cmd {
            Command::RevList => {
                if self.opts.commit_header {
                    self.out.extend_from_slice(&prefix);
                    self.out.extend_from_slice(b"commit ");
                    self.out.extend_from_slice(self.mark(s).as_bytes());
                    let name = self.name(&s.id, self.opts.abbrev_commit);
                    self.out.extend_from_slice(name.as_bytes());
                    for p in related {
                        self.out.push(b' ');
                        // Parents are never abbreviated here.
                        self.out.extend_from_slice(p.to_hex().as_bytes());
                    }
                    self.out.push(b'\n');
                }
                if !expanded.is_empty() {
                    self.out.extend_from_slice(&expanded);
                    self.out.push(b'\n');
                }
            }
            Command::Log => {
                if fmt.is_empty() && terminator {
                    return Ok(());
                }
                let end = if self.opts.zero { 0 } else { b'\n' };
                if !terminator && !self.first && self.graph.is_none() {
                    self.out.push(end);
                }
                if self.show_signature {
                    let block = self.signature_block(&s.id, commit, &commit.serialize());
                    self.out.extend_from_slice(&block);
                }
                self.out.extend_from_slice(&prefix);
                self.out.extend_from_slice(&expanded);
                if terminator && self.graph.is_none() {
                    self.out.push(end);
                }
            }
        }
        self.first = false;
        Ok(())
    }

    /// Whether the NUL that terminates a `tformat:` entry of `log -z`
    /// moves behind `diff` (see the caller).
    fn nul_after_diff(&self, diff: &[u8]) -> bool {
        self.cmd == Command::Log
            && self.opts.zero
            && !diff.is_empty()
            && matches!(
                self.style.pretty,
                Pretty::User {
                    terminator: true,
                    ..
                }
            )
            && self.out.last() == Some(&0)
            && crate::modes::get(self.repo.config).correctness.is_strict()
    }

    fn object(&mut self, id: &ObjectId, name: &[u8]) {
        if self.diverted(id) {
            return;
        }
        let mut hex = [0u8; rgit_hash::HashKind::MAX_HEX_LEN];
        self.out
            .extend_from_slice(id.hex_to_buf(&mut hex).as_bytes());
        if self.cmd == Command::RevList && self.opts.zero {
            self.out.push(0);
            if self.opts.object_names && !name.is_empty() {
                self.out.extend_from_slice(b"path=");
                self.out.extend_from_slice(name);
                self.out.push(0);
            }
            self.flush_if_full();
            return;
        }
        if self.opts.object_names {
            self.out.push(b' ');
            // Names are cut at a newline.
            let end = name.iter().position(|&b| b == b'\n').unwrap_or(name.len());
            self.out.extend_from_slice(&name[..end]);
        }
        self.out.push(b'\n');
        self.flush_if_full();
    }

    fn flush_if_full(&mut self) {
        if self.out.len() > 1 << 15 {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(prefix) = &self.opts.diff.line_prefix {
            // Every line (and every NUL-terminated record) starts with
            // the prefix.
            let mut with = Vec::with_capacity(self.out.len());
            for &b in &self.out {
                if self.line_start {
                    with.extend_from_slice(prefix);
                }
                with.push(b);
                self.line_start = b == b'\n' || b == 0;
            }
            self.out = with;
        }
        let captured = self.sink.is_none()
            && CAPTURE.with_borrow_mut(|c| match c {
                Some(c) => {
                    c.extend_from_slice(&self.out);
                    true
                }
                None => false,
            });
        if captured {
            // Kept for `log_captured`.
        } else if let Some(f) = self.sink.as_mut() {
            let _ = f.write_all(&self.out);
        } else if !self.opts.quiet {
            let mut lock = rgit_fs::stdio::stdout().lock();
            let _ = lock.write_all(&self.out);
            let _ = lock.flush();
        }
        self.out.clear();
    }
}

/// `--header`: the raw commit with the message indented, ended by NUL.
fn write_header(out: &mut Vec<u8>, raw: &[u8]) {
    let (head, message) = match raw.windows(2).position(|w| w == b"\n\n") {
        Some(i) => (&raw[..=i], &raw[i + 2..]),
        None => (raw, &raw[raw.len()..]),
    };
    out.extend_from_slice(head);
    out.push(b'\n');
    let message = message.strip_suffix(b"\n").unwrap_or(message);
    if !message.is_empty() {
        for line in message.split(|&b| b == b'\n') {
            out.extend_from_slice(b"    ");
            out.extend_from_slice(line);
            out.push(b'\n');
        }
    }
    out.push(0);
}

/// Whether the built-in formats of `log` show decorations
/// (`--decorate`, `log.decorate`; `auto` decorates on a terminal).
fn want_decorate(config: &ConfigSet, opt: Option<Decorate>) -> bool {
    match opt {
        Some(Decorate::No) => false,
        Some(Decorate::Short | Decorate::Full) => true,
        // `[log] decorate` without a value is "true".
        None if config
            .get("log.decorate")
            .is_some_and(|e| e.value.is_none()) =>
        {
            true
        }
        Some(Decorate::Auto) | None => match config.string("log.decorate") {
            Ok(Some(v)) if v == "short" || v == "full" => true,
            Ok(Some(v)) if v != "auto" => {
                rgit_config::value::parse_bool(Some(v.as_ref())).unwrap_or(false)
            }
            _ => rgit_fs::stdio::is_terminal(),
        },
    }
}

/// `git show` of single objects, in command-line order: commits as in
/// `log` (each at most once), annotated tags with their header and
/// message followed by the tagged object, trees as `tree <name>` and the
/// names of their entries, blobs as they are.
/// `show --textconv <rev>:<path>`: the blob through the textconv filter of
/// its path's diff driver (git-show(1)).
fn textconv_blob(p: &Printer<'_, '_>, name: &str, data: Vec<u8>) -> Result<Vec<u8>, Die> {
    let (Some(true), Some(d), Some((_, path))) =
        (p.opts.diff.textconv, p.diff.as_ref(), name.split_once(':'))
    else {
        return Ok(data);
    };
    let conv = d.repo.converter()?;
    let cmd = match conv.attr(path.as_bytes(), b"diff") {
        rgit_attr::State::Value(v) => {
            crate::diff::driver::load(&d.repo.config, &String::from_utf8_lossy(&v))?.textconv
        }
        _ => None,
    };
    match cmd {
        Some(cmd) => crate::diff::driver::run_textconv(&cmd, &data)
            .map_err(|()| Die::Fatal(crate::messages::cat_file::textconv_failed(name))),
        None => Ok(data),
    }
}

fn show_objects(
    p: &mut Printer<'_, '_>,
    mut paths: Option<paths::PathFilter>,
    limit: Option<&DiffLimit>,
) -> Result<i32, Die> {
    let repo = p.repo;
    let opts = p.opts;
    let mut shown = std::collections::HashSet::new();
    // `--grep`, `--author`, `--committer` leave commits out.
    let grep = if opts.grep.is_empty() {
        None
    } else {
        Some(CommitGrep::new(&opts.grep).map_err(Die::Fatal)?)
    };
    // Ref sets (`--all`, `--tags`, ...) stand for the objects their refs
    // point to, in ref order.
    let mut items: Vec<(String, ObjectId)> = Vec::new();
    for tip in &opts.tips {
        match tip {
            options::Tip::Rev { arg, .. } => match repo.resolver.resolve(arg) {
                Ok(id) => items.push((arg.clone(), id)),
                // `<rev>^@`: the parents of `<rev>`.
                Err(_) if arg.ends_with("^@") => {
                    let bad = || Die::Fatal(msg::bad_revision(arg));
                    let base = repo
                        .resolver
                        .resolve(&format!("{}^{{commit}}", &arg[..arg.len() - 2]))
                        .map_err(|_| bad())?;
                    let (_, data) = repo.objects.read(&base).ok().flatten().ok_or_else(bad)?;
                    let commit =
                        Commit::parse(repo.objects.hash_kind(), &data).map_err(|_| bad())?;
                    for parent in commit.parents().map_err(|_| bad())? {
                        items.push((parent.to_hex(), parent));
                    }
                }
                Err(_) => return Err(Die::Fatal(msg::bad_revision(arg))),
            },
            options::Tip::Refs {
                set,
                exclude,
                hidden,
                ..
            } => items.extend(tips::named_refs(
                repo,
                opts,
                set,
                exclude,
                hidden.as_deref(),
            )?),
        }
    }
    for (arg, id) in &items {
        let mut id = *id;
        let mut name = arg.clone();
        loop {
            let bad = || Die::Fatal(msg::bad_object(&id.to_hex()));
            if let Some(mut reader) = repo.objects.big_blob(&id) {
                // Large blobs go to the output as a stream.
                p.flush();
                if !p.opts.quiet {
                    let mut out = rgit_fs::stdio::stdout().lock();
                    let _ = std::io::copy(&mut reader, &mut out);
                    let _ = out.flush();
                }
                break;
            }
            let (kind, data) = repo.objects.read(&id).ok().flatten().ok_or_else(bad)?;
            match kind {
                ObjectKind::Commit => {
                    if shown.insert(id) && grep.as_ref().is_none_or(|g| grep_keeps(p, g, &data)) {
                        show_commit(p, &id, &mut paths, limit)?;
                    }
                }
                ObjectKind::Tag => {
                    let tag = rgit_object::Tag::parse(repo.objects.hash_kind(), &data)
                        .map_err(|_| bad())?;
                    if !p.first {
                        p.out.push(b'\n');
                    }
                    p.first = false;
                    show_tag_header(p, &tag);
                    let target = tag.object().map_err(|_| bad())?;
                    name = target.to_hex();
                    id = target;
                    continue;
                }
                ObjectKind::Tree => {
                    if !p.first {
                        p.out.push(b'\n');
                    }
                    p.first = false;
                    p.out
                        .extend_from_slice(format!("tree {name}\n\n").as_bytes());
                    for entry in TreeIter::new(repo.objects.hash_kind(), &data) {
                        let entry = entry.map_err(|_| bad())?;
                        p.out.extend_from_slice(entry.name);
                        if entry.mode_bits & 0o170000 == 0o040000 {
                            p.out.push(b'/');
                        }
                        p.out.push(b'\n');
                    }
                }
                ObjectKind::Blob => {
                    let data = textconv_blob(p, &name, data)?;
                    p.out.extend_from_slice(&data);
                }
            }
            break;
        }
        p.flush_if_full();
    }
    p.flush();
    Ok(0)
}

/// Whether the raw commit `raw` passes the text filters of `show`, its
/// message in the output encoding.
fn grep_keeps(p: &Printer<'_, '_>, grep: &CommitGrep, raw: &[u8]) -> bool {
    let raw = recode::for_grep(raw, &p.encoding);
    // `--author` and `--committer` see the identities as shown.
    match &p.style.mailmap {
        Some(mm) if !p.opts.grep.author.is_empty() || !p.opts.grep.committer.is_empty() => {
            grep.matches(&mm.rewrite_object(ObjectKind::Commit, &raw))
        }
        _ => grep.matches(&raw),
    }
}

/// One commit of `show`; with paths a commit that does not change them
/// (TREESAME) is left out.
fn show_commit(
    p: &mut Printer<'_, '_>,
    id: &ObjectId,
    paths: &mut Option<paths::PathFilter>,
    limit: Option<&DiffLimit>,
) -> Result<(), Die> {
    let walk_error = |id: ObjectId| Die::Fatal(msg::bad_object(&id.to_hex()));
    // `-S`, `-G`, `--find-object`, `--diff-filter`: a commit whose diff
    // keeps nothing is not shown at all.
    if let Some(limit) = limit {
        if !limit.keeps(p.repo, id)? {
            return Ok(());
        }
    }
    let opts = rgit_revwalk::walk::WalkOptions {
        no_walk: Some(rgit_revwalk::walk::NoWalk::Unsorted),
        prune: paths.is_some(),
        ..Default::default()
    };
    let commits = Commits {
        repo: p.repo,
        grep: None,
        grep_encoding: Vec::new(),
        patch_ids: None,
        paths: paths.take(),
        mailmap: None,
        diff_limit: None,
        line_log: None,
        missing: None,
        compact: None,
    };
    let mut walk = Walk::new(commits, opts);
    walk.push(id, false).map_err(walk_error)?;
    let shown = walk.next_shown().map_err(|id| walk_die(&walk, id));
    *paths = walk.source_mut().paths.take();
    if let Some(s) = shown? {
        p.commit(&walk, &s)?;
    }
    Ok(())
}

/// `tag <name>`, the tagger (and date) as the format shows them, an empty
/// line and the message.
fn show_tag_header(p: &mut Printer<'_, '_>, tag: &rgit_object::Tag) {
    let out = &mut p.out;
    out.extend_from_slice(b"tag ");
    out.extend_from_slice(tag.name().unwrap_or_default());
    out.push(b'\n');
    let pretty = &p.style.pretty;
    if *pretty != Pretty::Oneline
        && let Some(tagger) = tag.tagger()
    {
        let fuller = *pretty == Pretty::Fuller;
        out.extend_from_slice(if fuller { b"Tagger:     " } else { b"Tagger: " });
        out.extend_from_slice(&pretty::ident(&tagger, p.style.mailmap.as_ref()));
        out.push(b'\n');
        let date = || pretty::date_of(&tagger, &p.style.date_mode, &p.style.date_ctx);
        match pretty {
            Pretty::Medium => {
                out.extend_from_slice(b"Date:   ");
                out.extend_from_slice(date().as_bytes());
                out.push(b'\n');
            }
            Pretty::Fuller => {
                out.extend_from_slice(b"TaggerDate: ");
                out.extend_from_slice(date().as_bytes());
                out.push(b'\n');
            }
            _ => {}
        }
    }
    out.push(b'\n');
    out.extend_from_slice(tag.message());
}

/// The diff settings of `log` and `show`.
struct LogDiff {
    repo: crate::repository::Repo,
    opts: crate::diff::options::DiffOpts,
    formats: crate::diff::options::Formats,
    merges: MergeDiff,
    /// Only merges get a diff (`--diff-merges=<format>` without a diff
    /// format).
    merges_only: bool,
    /// `--combined-all-paths`.
    combined_all_paths: bool,
    /// Root commits get a diff against the empty tree.
    show_root: bool,
    /// The paths the diffs are limited to (the walk's, unless
    /// `--full-diff`).
    pathspec: rgit_pathspec::Pathspec,
    /// The diff limit, for `-m` (only the parents that pass get an entry).
    limit: Option<DiffLimit>,
}

/// The diff `log` shows after every commit: only when a diff format was
/// asked for; merges get none unless `--diff-merges` (or `--first-parent`)
/// says so.
fn log_diff(ctx: &Context, opts: &Options, cmd: Command) -> Result<Option<LogDiff>, Die> {
    if cmd != Command::Log {
        return Ok(None);
    }
    let mut d = opts.diff.clone();
    let limiting = limits_commits(opts);
    // `-c`, `--cc`, `--dd` and `--remerge-diff` imply `-p`; `--diff-merges`
    // only for merges (for all commits when the commits are limited by
    // their diff).
    let mut merges_only = false;
    if opts.merges_patch == MergesPatch::Merges && !opts.show && !d.no_output && !any_format(&d) {
        d.patch = true;
        merges_only = !limiting;
    }
    if (opts.show || opts.merges_patch == MergesPatch::All) && !d.no_output {
        // `show` defaults to a patch.
        d.patch |= !any_format(&d);
    }
    let d = &d;
    // `-m` with a diff limit names the parents that pass even without a
    // diff format.
    let separate = limiting
        && opts.merges == Some(MergeDiff::Separate)
        && !opts.walk.first_parent
        && !d.no_output;
    let formats = if any_format(d) {
        d.formats(false)?
    } else if separate {
        crate::diff::options::Formats::default()
    } else {
        return Ok(None);
    };
    if !formats.any() && !separate {
        return Ok(None);
    }
    let mut diff_opts = d.clone();
    if diff_opts.color.is_none() {
        diff_opts.color = opts.color;
    }
    // `-z` also ends the paths of raw and name output with NUL.
    diff_opts.nul |= opts.zero;
    // log and show run textconv filters unless told otherwise; diff-tree
    // does not.
    if diff_opts.textconv.is_none() && !opts.plumbing {
        diff_opts.textconv = Some(true);
    }
    if let (None, Abbrev::Digits(n)) = (diff_opts.abbrev, opts.abbrev) {
        // `--abbrev=<n>` also abbreviates the ids of raw output.
        diff_opts.abbrev = Some(Some(n));
    }
    let mut repo = crate::repository::Repo::open(ctx, Mode::Required)?;
    repo.attributes_without_index()?;
    diff_opts.resolve_objects(&mut repo)?;
    let merges = match opts.merges {
        // Only the first parent is walked.
        Some(MergeDiff::Separate) if opts.walk.first_parent => MergeDiff::FirstParent,
        Some(m) => m,
        None if opts.walk.first_parent => MergeDiff::FirstParent,
        None if opts.show => MergeDiff::Dense,
        None => MergeDiff::Off,
    };
    // diff-tree picks the commits to show itself.
    let show_root = opts.root
        || opts.plumbing
        || repo
            .config
            .bool("log.showRoot")
            .ok()
            .flatten()
            .unwrap_or(true);
    Ok(Some(LogDiff {
        repo,
        opts: diff_opts,
        formats,
        merges,
        merges_only,
        combined_all_paths: opts.combined_all_paths,
        show_root,
        pathspec: rgit_pathspec::Pathspec::default(),
        limit: None,
    }))
}

/// The encoding `--grep`, `--author` and `--committer` match in: the
/// output encoding (`--encoding`, else `i18n.logOutputEncoding`).
fn grep_encoding(repo: &Repo<'_>, opts: &Options) -> Vec<u8> {
    opts.encoding
        .as_ref()
        .map(|e| e.as_bytes().to_vec())
        .unwrap_or_else(|| recode::output_encoding(repo.config))
}

/// `-S`, `-G`, `--find-object` or `--diff-filter` limit the commits of
/// `log` and `show` to those whose diff keeps a change; `whatchanged`
/// always does.
fn limits_commits(opts: &Options) -> bool {
    let d = &opts.diff;
    !opts.plumbing
        && (opts.changed_only
            || d.pickaxe.is_some()
            || !d.find_object.is_empty()
            || d.diff_filter.is_active())
}

/// `-S`, `-G`, `--find-object`, `--diff-filter` of `log` and `show`: the
/// commits are limited to those whose diff keeps a change.
fn commit_diff_limit(
    ctx: &Context,
    repo: &Repo<'_>,
    cmd: Command,
    opts: &Options,
    paths: &[String],
) -> Result<Option<DiffLimit>, Die> {
    let d = &opts.diff;
    if cmd != Command::Log || !limits_commits(opts) {
        return Ok(None);
    }
    let mut drepo = crate::repository::Repo::open(ctx, Mode::Required)?;
    drepo.attributes_without_index()?;
    let mut dopts = d.clone();
    // log is porcelain: the pickaxe sees textconv output.
    dopts.textconv = Some(dopts.textconv.unwrap_or(true));
    dopts.resolve_objects(&mut drepo)?;
    // Option conflicts (`-G` with `-S`, ...) are fatal before the walk.
    crate::diff::output::Output::new(
        Some(&drepo),
        drepo.hash,
        &dopts,
        crate::diff::options::Formats::default(),
        true,
    )?;
    let show_root = opts.root
        || drepo
            .config
            .bool("log.showRoot")
            .ok()
            .flatten()
            .unwrap_or(true);
    let merges = match opts.merges {
        // Only the first parent is walked.
        Some(MergeDiff::Separate) if opts.walk.first_parent => MergeDiff::FirstParent,
        Some(m) => m,
        None if opts.walk.first_parent => MergeDiff::FirstParent,
        None if opts.show => MergeDiff::Dense,
        None => MergeDiff::Off,
    };
    Ok(Some(DiffLimit {
        show_root,
        repo: drepo,
        opts: dopts,
        pathspec: paths::parse_pathspec(ctx, repo, paths)?,
        merges,
    }))
}

/// A diff format was asked for.
fn any_format(d: &crate::diff::options::DiffOpts) -> bool {
    d.raw
        || d.patch
        || d.name_only
        || d.name_status
        || d.numstat
        || d.stat
        || d.shortstat
        || d.summary
        || d.check
        || d.dirstat.is_some()
}

/// The lane colours of `--graph` (`log.graphColors`, comma-separated
/// colours; invalid ones are skipped with a warning).
fn graph_colors(config: &ConfigSet) -> Vec<String> {
    let Ok(Some(value)) = config.string("log.graphColors") else {
        return graph::default_colors();
    };
    let value = value.to_string();
    let mut out = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        match rgit_config::color::parse_color(part) {
            Some(c) => out.push(c),
            None => {
                let _ = writeln!(
                    std::io::stderr(),
                    "warning: {}",
                    msg::invalid_graph_color(part)
                );
            }
        }
    }
    if out.is_empty() {
        return graph::default_colors();
    }
    out
}

/// The settings of a user format.
fn user_settings(
    repo: &Repo<'_>,
    opts: &Options,
    pretty: &Pretty,
    cmd: Command,
) -> Result<Settings, Die> {
    let color = crate::color::want(repo.config, Some("color.diff"), opts.color)?;
    let colors = if color {
        let commit = crate::color::slot(repo.config, "color.diff.commit", YELLOW)?;
        Some(decorate::colors(repo.config, commit)?)
    } else {
        None
    };
    let date_mode = if *pretty == Pretty::Reference && !opts.date_given {
        rgit_date::DateMode::new(rgit_date::DateStyle::Short)
    } else {
        opts.date_mode.clone()
    };
    let trailers = rgit_trailer::Config::from_config(repo.config)
        .map(|(c, _)| c)
        .unwrap_or_default();
    let columns = std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse::<usize>().ok())
        .filter(|&c| c > 0)
        .unwrap_or(80);
    Ok(Settings {
        // The mailmap (a file read, a blob resolved) only for formats that
        // show a mapped name or address.
        mailmap: match pretty {
            Pretty::User { format, .. } if !format.is_empty() && !format_maps_idents(format) => {
                rgit_porcelain::pretty::Mailmap::default()
            }
            _ => mailmap::Mailmap::load(repo).0,
        },
        date_mode,
        date_ctx: DateContext::from_env(),
        color,
        colors,
        trailers,
        columns,
        notes: opts.notes.show != Some(false) && cmd == Command::Log,
        source: cmd == Command::Log,
    })
}

/// Run the walk and print the result.
fn run(ctx: &Context, repo: &Repo<'_>, cmd: Command, opts: &Options) -> Result<i32, Die> {
    // `--missing=<action>` other than `error` and
    // `--exclude-promisor-objects` never fetch missing objects.
    if opts.exclude_promisor || opts.missing.is_some_and(|m| m != options::Missing::Error) {
        crate::promisor::lazy().set_enabled(false);
    }
    let mut resolved = tips::resolve(repo, opts)?;
    if opts.merge {
        let given = if resolved.paths.is_empty() {
            rgit_pathspec::Pathspec::default()
        } else {
            paths::parse_pathspec(ctx, repo, &resolved.paths)?
        };
        resolved.paths = tips::merge_paths(repo, &given);
    }
    if resolved.no_revisions && !opts.stdin && !opts.bisect {
        // Only paths: like no arguments at all.
        match cmd {
            // With `--objects` (and its `-edge` and `--verify-objects`
            // forms) git lists nothing instead of printing the usage.
            Command::RevList if opts.objects.is_some() && opts.default_rev.is_none() => {}
            Command::RevList if opts.default_rev.is_none() => {
                let _ = std::io::stderr().write_all(msg::REV_LIST_USAGE.as_bytes());
                return Err(Die::Exit(rgit_options::EXIT_USAGE));
            }
            _ => match repo.default_revision(cmd, opts) {
                Ok(rev) => resolved.push_default(repo, rev.as_deref().unwrap_or("HEAD"))?,
                Err(e) => {
                    if cmd == Command::Log {
                        crate::pager::setup_for(ctx, repo.config, "log", true)?;
                    }
                    return Err(e);
                }
            },
        }
    }
    if cmd == Command::RevList
        && opts.only_alternate_refs()
        && resolved.commits.is_empty()
        && resolved.pending.is_empty()
    {
        let _ = std::io::stderr().write_all(msg::REV_LIST_USAGE.as_bytes());
        return Err(Die::Exit(rgit_options::EXIT_USAGE));
    }
    if cmd == Command::RevList && opts.test_bitmap {
        return bitmap::test_bitmap(ctx, repo.setup, &resolved);
    }
    if cmd == Command::RevList
        && bitmap::eligible(opts, &resolved)
        && let Some(code) = bitmap::run(ctx, repo.setup, opts, &resolved)?
    {
        return Ok(code);
    }
    let commit_color = match cmd {
        Command::Log => {
            let pager = if opts.show { "show" } else { "log" };
            crate::pager::setup_for(ctx, repo.config, pager, true)?;
            let on = crate::color::want(repo.config, Some("color.diff"), opts.color)?;
            if on {
                Some(crate::color::slot(
                    repo.config,
                    "color.diff.commit",
                    YELLOW,
                )?)
            } else {
                None
            }
        }
        Command::RevList => None,
    };
    if opts.walk.ancestry_path && opts.ancestry.is_empty() && !resolved.commits.iter().any(|c| c.1)
    {
        return Err(Die::Fatal(msg::NO_BOTTOM_COMMITS.to_string()));
    }
    let grep = if opts.grep.is_empty() {
        None
    } else {
        Some(CommitGrep::new(&opts.grep).map_err(Die::Fatal)?)
    };
    let walk_error = |id: ObjectId| Die::Fatal(msg::bad_object(&id.to_hex()));
    let bisecting = cmd == Command::RevList && (opts.bisect || opts.bisect_vars || opts.bisect_all);
    let mut walk_opts = opts.walk.clone();
    if bisecting {
        // The whole selection counts, whatever `-n` or `--reverse` say.
        walk_opts.max_count = None;
        walk_opts.skip = 0;
        walk_opts.reverse = false;
        // The weights count through the rewritten parents.
        walk_opts.rewrite_parents = true;
    }
    // `--max-count-oldest`: the last commits of the whole walk.
    let oldest = opts
        .max_count_oldest
        .then_some(walk_opts.max_count)
        .flatten();
    let reverse = walk_opts.reverse;
    if opts.max_count_oldest {
        walk_opts.max_count = None;
        walk_opts.reverse = false;
    }
    let mut follow = follow_filter(ctx, repo, cmd, opts, &resolved.paths)?;
    let line_log = if opts.line_ranges.is_empty() || cmd != Command::Log {
        None
    } else {
        let l = setup_line_log(ctx, repo, opts, &resolved)?;
        walk_opts.prune = true;
        // The line log simplifies merges itself: a merge that leaves the
        // ranges alone on one side follows that parent only, also with
        // `--full-history` (observed: the output is the same as without).
        walk_opts.full_history = false;
        if !opts.order_given {
            walk_opts.order = rgit_revwalk::walk::Order::Topo;
        }
        walk_opts.rewrite_parents |= opts.parents || opts.children || opts.graph;
        Some(std::rc::Rc::new(l))
    };
    let max_count = walk_opts.max_count;
    let paths = if line_log.is_some() {
        None
    } else if follow.is_some() {
        // `-n` counts the commits the filter shows.
        walk_opts.max_count = None;
        None
    } else {
        path_filter(ctx, repo, opts, &resolved.paths, &mut walk_opts)?
    };
    let cherry_repo = if walk_opts.cherry_pick || walk_opts.cherry_mark {
        Some(crate::repository::Repo::open(ctx, Mode::Required)?)
    } else {
        None
    };
    let patch_ids = match &cherry_repo {
        Some(r) => Some(
            crate::patch_id::CommitIds::new(r).with_pathspec(paths::parse_pathspec(
                ctx,
                repo,
                &resolved.paths,
            )?),
        ),
        None => None,
    };
    let use_mailmap = opts.mailmap.unwrap_or_else(|| {
        cmd == Command::Log
            && repo
                .config
                .bool("log.mailmap")
                .ok()
                .flatten()
                .unwrap_or(true)
    });
    let ident_grep = !opts.grep.author.is_empty() || !opts.grep.committer.is_empty();
    let mut diff_limit = commit_diff_limit(ctx, repo, cmd, opts, &resolved.paths)?;
    // With `--graph` the walk keeps every commit and the drawing goes on
    // through the ones the diff limit leaves out (`...`, like git).
    let graph_limit = if opts.graph && !opts.count {
        diff_limit.take()
    } else {
        None
    };
    if graph_limit.is_some() {
        // `-n` counts the commits shown.
        walk_opts.max_count = None;
    }
    let tracker = missing::Tracker::new(repo, opts);
    for (id, kind) in &resolved.missing {
        // A missing start of the walk is let go by
        // `--missing=allow-promisor`.
        if tracker.borrow().is_allow_promisor() {
            continue;
        }
        tracker.borrow_mut().missing_tip(id, kind)?;
    }
    // A sorted walk reads every commit before it shows one: for
    // `--oneline` the walk keeps what the entries need.
    let oneline = opts.pretty == Some(Pretty::Oneline) && line_log.is_none();
    let sorted = walk_opts.order != rgit_revwalk::walk::Order::Default || walk_opts.reverse;
    let compact = (oneline && sorted).then(Compact::default);
    // Whether the walk and the entries are all that read the commits:
    // then the walk reads only the start of each one, for `--oneline` as
    // far as the subject, with path limiting the headers (decided below,
    // once the output is set up).
    let limited_by_path = paths.is_some();
    let heads = (oneline || limited_by_path)
        && grep.is_none()
        && follow.is_none()
        && diff_limit.is_none()
        && graph_limit.is_none()
        && patch_ids.is_none()
        && walk_opts.order != rgit_revwalk::walk::Order::AuthorDate
        && !opts.walk_reflogs
        && opts.objects.is_none()
        && opts.linear_break.is_none()
        && !bisecting;
    let mut walk = Walk::new(
        Commits {
            repo,
            grep,
            grep_encoding: grep_encoding(repo, opts),
            patch_ids,
            paths,
            mailmap: (use_mailmap && ident_grep).then(|| mailmap::Mailmap::load(repo)),
            diff_limit,
            line_log: line_log.clone(),
            missing: Some(tracker.clone()),
            compact: compact.clone(),
        },
        walk_opts,
    );
    for (id, negative, side) in &resolved.commits {
        walk.push_side(id, *negative, *side).map_err(walk_error)?;
    }
    for arg in &opts.ancestry {
        let id = repo
            .resolver
            .resolve(arg)
            .and_then(|id| repo.resolver.peel_to_commit(&id))
            .map_err(|_| Die::Fatal(msg::bad_revision(arg)))?;
        walk.ancestry_target(&id).map_err(walk_error)?;
    }
    let hexlen = repo.objects.hash_kind().hex_len();
    let abbrev_len = match opts.abbrev {
        Abbrev::Default => repo.resolver.default_abbrev(),
        Abbrev::Digits(n) => n.min(hexlen),
        Abbrev::Full => hexlen,
    };
    let pretty = opts.pretty.clone().unwrap_or(Pretty::Medium);
    let is_user = matches!(pretty, Pretty::User { .. } | Pretty::Reference);
    // `log.decorate` does not apply to the raw format, only `--decorate`.
    let decorate = cmd == Command::Log
        && !is_user
        && match (&pretty, opts.decorate) {
            (Pretty::Raw, None) => false,
            (_, d) => want_decorate(repo.config, d),
        };
    let mut filter = opts.decorate_filter.clone();
    filter.full = match opts.decorate {
        Some(Decorate::Full) => Some(true),
        Some(Decorate::Short) => Some(false),
        _ => None,
    };
    // A user format reads the refs only when it can show decorations.
    let user_decorates = match &pretty {
        Pretty::User { format, .. } => format_decorates(format),
        _ => false,
    };
    let decorations = (decorate || user_decorates).then(|| decorate::load(repo, &filter));
    let deco_colors = match &commit_color {
        Some(c) if decorate => Some(decorate::colors(repo.config, c.clone())?),
        _ => None,
    };
    let user = if is_user {
        Some(user_settings(repo, opts, &pretty, cmd)?)
    } else {
        None
    };
    if cmd == Command::RevList && opts.notes.show == Some(true) {
        return Err(Die::Fatal(
            crate::messages::notes::REV_LIST_NOTES.to_owned(),
        ));
    }
    let notes_shown =
        cmd == Command::Log && !is_user && opts.notes.shown(opts.pretty_arg.is_none());
    let notes = if (is_user && cmd == Command::Log && opts.notes.show != Some(false)) || notes_shown
    {
        Some(load_notes(repo, &opts.notes)?)
    } else {
        None
    };
    let show_signature = cmd == Command::Log
        && opts.show_signature.unwrap_or_else(|| {
            repo.config
                .bool("log.showsignature")
                .ok()
                .flatten()
                .unwrap_or(false)
        });
    let formats_signature = match &pretty {
        Pretty::User { format, .. } => format.windows(2).any(|w| w == b"%G"),
        _ => false,
    };
    let signing = if show_signature || formats_signature {
        Some(crate::signing::Settings::from_config(repo.config)?)
    } else {
        None
    };
    let signature_colors = match &commit_color {
        Some(_) if show_signature => {
            let colors = crate::diff::color::from_config(repo.config)?;
            Some((colors.frag, colors.whitespace))
        }
        _ => None,
    };
    // `log --color`: the matches of the text filters are coloured.
    let highlight = match (&commit_color, opts.grep.is_empty()) {
        (Some(_), false) => CommitGrep::new(&opts.grep)
            .ok()
            .map(|grep| -> Result<pretty::Highlight, Die> {
                let (mut selected, mut matched) = (String::new(), "\x1b[1;31m".to_string());
                for e in repo.config.entries() {
                    let name = e.name.to_string();
                    let target = match name.as_str() {
                        "color.grep.selected" => &mut selected,
                        "color.grep.match" | "color.grep.matchselected" => &mut matched,
                        _ => continue,
                    };
                    *target = crate::color::slot(repo.config, &name, "")?;
                }
                Ok(pretty::Highlight {
                    grep,
                    selected,
                    matched,
                })
            })
            .transpose()?,
        _ => None,
    };
    let style = Style {
        // A user format maps through its own settings; the style's mailmap
        // is for the built-in formats and the author/committer filters.
        mailmap: (use_mailmap
            && match &pretty {
                Pretty::User { format, .. } => format.is_empty() || ident_grep,
                _ => true,
            })
        .then(|| mailmap::Mailmap::load(repo).0),
        pretty,
        date_mode: opts.date_mode.clone(),
        date_ctx: DateContext::from_env(),
        commit_color,
        zero: opts.zero,
        tab_width: opts.tab_width,
        highlight,
    };
    let mut p = Printer {
        repo,
        cmd,
        opts,
        abbrev_len,
        style,
        user,
        decorations,
        decorate,
        deco_colors,
        notes,
        notes_shown,
        sources: None,
        encoding: opts
            .encoding
            .as_ref()
            .map(|e| e.as_bytes().to_vec())
            .unwrap_or_else(|| recode::output_encoding(repo.config)),
        out: Vec::with_capacity(1 << 16),
        sink: None,
        first: true,
        dist: None,
        deco_only: false,
        graph: None,
        ended_line: true,
        child_shown: std::collections::HashSet::new(),
        done_shown: std::collections::HashSet::new(),
        neg_tips: Vec::new(),
        neg_ancestors: std::cell::RefCell::new(None),
        sym_tips: Vec::new(),
        sym_ancestors: std::cell::RefCell::new(None),
        follow: None,
        line_log: None,
        line_paths: std::cell::RefCell::new(None),
        next: None,
        reflog: None,
        line_start: true,
        diff: match log_diff(ctx, opts, cmd)? {
            Some(mut d) => {
                if !opts.full_diff && !resolved.paths.is_empty() {
                    d.pathspec = paths::parse_pathspec(ctx, repo, &resolved.paths)?;
                }
                if d.merges == MergeDiff::Separate {
                    d.limit = commit_diff_limit(ctx, repo, cmd, opts, &resolved.paths)?;
                }
                Some(d)
            }
            None => None,
        },
        store: None,
        usage: opts.disk_usage.map(|_| 0),
        signing,
        show_signature,
        signature_colors,
        signature_cache: std::cell::RefCell::new(None),
        compact,
    };
    if let (Command::Log, Some(path)) = (cmd, opts.diff.output.as_ref()) {
        let full = rgit_fs::path::current_dir().unwrap_or_default().join(path);
        let f = std::fs::File::create(&full).map_err(|e| {
            Die::Fatal(msg::could_not_open_for_writing(
                path,
                &crate::global::strerror(&e),
            ))
        })?;
        p.sink = Some(f);
    }
    p.line_log = line_log;
    // Only `rgit.performance.partialCommits` stops inflating a commit
    // before its end; by default each one is inflated whole.
    let partial = heads && crate::modes::get(repo.config).performance.partial_commits;
    if heads && limited_by_path {
        let store = p.compact.get_or_insert_with(Compact::default).clone();
        {
            let mut s = store.borrow_mut();
            s.read_heads(true, partial);
            s.shown_cost = if p.diff.is_some() { 2 } else { 1 };
        }
        walk.source_mut().compact = Some(store);
    } else if heads && p.diff.is_none() && !p.show_signature {
        // A streamed walk keeps the heads only while it may still show
        // them.
        let store = p
            .compact
            .get_or_insert_with(|| std::rc::Rc::new(CompactStore::bounded().into()))
            .clone();
        store.borrow_mut().read_heads(false, partial);
        walk.source_mut().compact = Some(store);
    }
    if opts.graph {
        let palette = p
            .style
            .commit_color
            .as_ref()
            .map(|_| graph_colors(repo.config));
        let mut g = graph::Graph::new(palette);
        let indent = opts.graph_indent.unwrap_or_else(|| {
            repo.config
                .bool("log.graphIndent")
                .ok()
                .flatten()
                .unwrap_or(true)
        });
        g.set_indent(indent);
        g.set_lane_limit(opts.graph_lane_limit);
        p.graph = Some(g);
    }
    if opts.unpacked || opts.no_kept || opts.disk_usage.is_some() {
        let setup = repo.setup.clone();
        p.store = Some(crate::repo_objects::Repo::open(ctx, setup)?);
    }
    if (is_user || opts.source) && cmd == Command::Log {
        let mut map = HashMap::new();
        // The merge bases of `a...b` (named by their ids) come first.
        for ((id, neg, _), name) in resolved.commits.iter().zip(&resolved.sources) {
            if *neg && *name == id.to_hex() {
                map.entry(*id).or_insert_with(|| name.clone());
            }
        }
        for ((id, _, _), name) in resolved.commits.iter().zip(&resolved.sources) {
            map.entry(*id).or_insert_with(|| name.clone());
        }
        // A walk that reorders its output (`--graph`, `--topo-order`, an
        // excluded tip, ...) settles the sources while it walks in date
        // order, before anything is shown.
        let limited = resolved.commits.iter().any(|c| c.1)
            || opts.graph
            || opts.walk.order != rgit_revwalk::walk::Order::Default
            || opts.walk.boundary
            || opts.walk.cherry_pick
            || opts.walk.cherry_mark;
        if limited {
            settle_sources(repo, &resolved, opts.walk.first_parent, &mut map);
        }
        p.sources = Some(map);
    }
    p.neg_tips = resolved
        .commits
        .iter()
        .filter(|c| c.1)
        .map(|c| c.0)
        .collect();
    if opts.walk.first_parent
        && opts.walk.boundary
        && resolved.commits.iter().any(|c| c.2.is_some())
    {
        p.sym_tips = resolved
            .commits
            .iter()
            .filter(|c| !c.1)
            .map(|c| c.0)
            .collect();
    }
    if opts.walk_reflogs {
        let mut scratch = opts.walk.clone();
        let paths = path_filter(ctx, repo, opts, &resolved.paths, &mut scratch)?;
        return reflog_walk::run_reflogs(&mut p, &walk, paths);
    }
    if let Some(mode) = opts.objects {
        let pathspec = if resolved.paths.is_empty() {
            None
        } else {
            Some(paths::parse_pathspec(ctx, repo, &resolved.paths)?)
        };
        return run_objects(&mut p, &mut walk, &resolved, mode, pathspec, &tracker);
    }
    // `show` walks only for ranges, exclusions and `-<n>`; ref sets such
    // as `--all` name single objects too.
    let single = |t: &options::Tip| match t {
        options::Tip::Rev { arg, negate } => {
            !negate && !arg.contains("..") && !arg.starts_with('^') && !arg.ends_with("^!")
        }
        options::Tip::Refs { set, negative, .. } => {
            !negative
                && !matches!(
                    set,
                    options::RefSet::Indexed | options::RefSet::AlternateRefs
                )
        }
    };
    if opts.show && !opts.merge && opts.walk.max_count.is_none() && opts.tips.iter().all(single) {
        if opts.graph {
            return Err(Die::Fatal(msg::cannot_be_used_together(
                "--no-walk",
                "--graph",
            )));
        }
        let mut scratch = opts.walk.clone();
        // `--remerge-diff` turns history simplification off (t4069 13, 15).
        let paths = if opts.merges == Some(MergeDiff::Remerge) {
            None
        } else {
            path_filter(ctx, repo, opts, &resolved.paths, &mut scratch)?
        };
        let limit = commit_diff_limit(ctx, repo, cmd, opts, &resolved.paths)?;
        return show_objects(&mut p, paths, limit.as_ref());
    }
    if bisecting {
        return run_bisect(&mut p, &mut walk);
    }
    let mut kept = match oldest {
        Some(n) => Some(keep_oldest(&mut walk, n, reverse)?),
        None => None,
    };
    if p.graph.is_some() && !opts.count {
        // The graph looks two commits ahead.
        let mut queue = std::collections::VecDeque::new();
        let mut done = false;
        let mut passed = 0usize;
        loop {
            while !done && queue.len() < 3 {
                match next_shown(&mut walk, &mut kept)? {
                    Some(s) => queue.push_back(s),
                    None => done = true,
                }
            }
            let Some(s) = queue.pop_front() else {
                break;
            };
            if opts.walk.boundary {
                p.done_shown.insert(s.id);
            }
            if opts.walk.boundary && !s.boundary {
                let parents = walk.parents(&s.id).map(<[ObjectId]>::to_vec);
                // All parents: the boundary shows the later ones too.
                p.child_shown.extend(parents.unwrap_or_default());
            }
            p.next = queue.front().map(|n: &Shown| graph::Next {
                id: n.id,
                root: !n.boundary && !p.graph_parents_split(&walk, &n.id, n.boundary).1,
                last: done && queue.len() == 1,
            });
            if let Some(limit) = &graph_limit {
                if !s.boundary && !limit.keeps(repo, &s.id)? {
                    // Drawn but not shown: the next shown commit starts
                    // with `...`.
                    p.skip_in_graph(&walk, &s);
                    continue;
                }
                if max_count.is_some_and(|m| passed >= m) {
                    break;
                }
                passed += 1;
            }
            p.commit(&walk, &s)?;
        }
        p.flush();
        return Ok(0);
    }
    if opts.maximal_only {
        let mut all = Vec::new();
        while let Some(s) = next_shown(&mut walk, &mut kept)? {
            all.push(s);
        }
        kept = Some(maximal(&walk, all).into());
    }
    let (mut left, mut right, mut same) = (0usize, 0usize, 0usize);
    let mut shown = 0usize;
    // `--show-linear-break`: the parents of the last commit shown.
    let mut last_parents: Option<Vec<ObjectId>> = None;
    while let Some(s) = next_shown(&mut walk, &mut kept)? {
        if let Some(f) = &mut follow {
            if max_count.is_some_and(|m| shown >= m) {
                break;
            }
            let mut parents = walk.parents(&s.id).unwrap_or_default().to_vec();
            if opts.walk.first_parent {
                parents.truncate(1);
            }
            let path = f.path_of(&s.id).to_vec();
            if !f.show(repo, &s.id, &parents).map_err(walk_error)? {
                continue;
            }
            p.follow = Some((path, f.source.take()));
            shown += 1;
        }
        if opts.count {
            if opts.walk.cherry_mark && s.same {
                same += 1;
            } else if s.side == Some(Side::Left) {
                left += 1;
            } else {
                right += 1;
            }
            continue;
        }
        if let Some(barrier) = &opts.linear_break {
            // A commit continues the line of the previous one when it is
            // one of its parents.
            let linear = last_parents.as_ref().is_none_or(|lp| lp.contains(&s.id));
            if !linear {
                p.out.push(b'\n');
                p.out.extend_from_slice(barrier.as_bytes());
                p.out.push(b'\n');
            }
            let parents = match repo.read_commit(&s.id) {
                Some((c, _)) => repo.parents(&s.id, &c),
                None => Vec::new(),
            };
            last_parents = Some(parents);
        }
        p.commit(&walk, &s)?;
    }
    if opts.count {
        let text = match (opts.left_right, opts.walk.cherry_mark) {
            (true, true) => format!("{left}\t{right}\t{same}\n"),
            (true, false) => format!("{left}\t{right}\n"),
            (false, true) => format!("{}\t{same}\n", left + right),
            (false, false) => format!("{}\n", left + right),
        };
        p.out.extend_from_slice(text.as_bytes());
    }
    p.finish_usage();
    p.flush();
    Ok(0)
}

/// The next commit of the walk, or of the list `kept` when there is one.
fn next_shown(
    walk: &mut Walk<Commits<'_, '_>>,
    kept: &mut Option<std::collections::VecDeque<Shown>>,
) -> Result<Option<Shown>, Die> {
    match kept {
        Some(list) => Ok(list.pop_front()),
        None => walk.next_shown().map_err(|id| walk_die(walk, id)),
    }
}

/// The error for a walk that stopped at the unreadable commit `id`: a
/// missing parent fails the traversal of its child, anything else is a
/// bad object.
fn walk_die(walk: &Walk<Commits<'_, '_>>, id: ObjectId) -> Die {
    walk_failed(walk, id, false)
}

/// [`walk_die`]; `setup` reports every missing parent as a failed setup.
fn walk_failed(walk: &Walk<Commits<'_, '_>>, id: ObjectId, setup: bool) -> Die {
    let Some(failure) = walk.traverse_failure().filter(|f| f.parent() == id) else {
        return Die::Fatal(msg::bad_object(&id.to_hex()));
    };
    // A parent that exists but is no commit is named as such.
    match walk.source().repo.objects.kind_of(&id) {
        Some(k) if k != ObjectKind::Commit => {
            eprintln!("error: {}", msg::object_not_a_commit(&id.to_hex()));
        }
        _ => eprintln!("error: {}", msg::could_not_read(&id.to_hex())),
    }
    Die::Fatal(match failure {
        _ if setup => msg::walk_setup_failed().to_string(),
        TraverseFailure::Parents { commit, .. } => {
            msg::failed_to_traverse_parents(&commit.to_hex())
        }
        TraverseFailure::Simplify { commit, parent } => {
            msg::cannot_simplify(&commit.to_hex(), &parent.to_hex())
        }
        TraverseFailure::Setup { .. } => msg::walk_setup_failed().to_string(),
    })
}

/// `--max-count-oldest=<n>`: the last `n` commits of the walk (boundary
/// commits do not count), turned around for `--reverse`.
fn keep_oldest(
    walk: &mut Walk<Commits<'_, '_>>,
    n: usize,
    reverse: bool,
) -> Result<std::collections::VecDeque<Shown>, Die> {
    let mut all = Vec::new();
    while let Some(s) = walk.next_shown().map_err(|id| walk_die(walk, id))? {
        all.push(s);
    }
    let shown = all.iter().filter(|s| !s.boundary).count();
    let mut skip = shown.saturating_sub(n);
    let mut out: std::collections::VecDeque<Shown> = all
        .into_iter()
        .filter(|s| {
            if s.boundary || skip == 0 {
                return true;
            }
            skip -= 1;
            false
        })
        .collect();
    // Boundary commits only for the commits that are left.
    let mut parents = std::collections::HashSet::new();
    for s in out.iter().filter(|s| !s.boundary) {
        parents.extend(walk.parents(&s.id).unwrap_or_default().iter().copied());
    }
    out.retain(|s| !s.boundary || parents.contains(&s.id));
    if reverse {
        out.make_contiguous().reverse();
    }
    Ok(out)
}

/// `--maximal-only`: the commits of `shown` no other one of them reaches.
fn maximal<S: CommitSource>(walk: &Walk<S>, shown: Vec<Shown>) -> Vec<Shown> {
    let mut reached = std::collections::HashSet::new();
    let mut stack: Vec<ObjectId> = shown
        .iter()
        .flat_map(|s| walk.parents(&s.id).unwrap_or_default().to_vec())
        .collect();
    while let Some(id) = stack.pop() {
        if reached.insert(id) {
            stack.extend(walk.parents(&id).unwrap_or_default().iter().copied());
        }
    }
    shown
        .into_iter()
        .filter(|s| !reached.contains(&s.id))
        .collect()
}

/// A byte count in the largest binary unit it reaches, with two
/// decimals (`--disk-usage=human`).
pub(super) fn human_size(n: u64) -> String {
    const UNITS: [(u32, &str); 3] = [(30, "GiB"), (20, "MiB"), (10, "KiB")];
    for (shift, unit) in UNITS {
        if n >= 1 << shift {
            // Hundredths, rounded.
            let unit_size = 1u128 << shift;
            let h = (u128::from(n) * 100 + unit_size / 2) / unit_size;
            return format!("{}.{:02} {unit}", h / 100, h % 100);
        }
    }
    if n == 1 {
        "1 byte".to_string()
    } else {
        format!("{n} bytes")
    }
}

/// `--objects`: the commits, then the tags, trees and blobs they need.
/// `rev-list --bisect`, `--bisect-vars` and `--bisect-all`: the commit
/// halfway between the included and the excluded ones (rgit_revwalk::bisect).
fn run_bisect(p: &mut Printer<'_, '_>, walk: &mut Walk<Commits<'_, '_>>) -> Result<i32, Die> {
    let opts = p.opts;
    let mut list = Vec::new();
    // The reference walks the whole list before choosing, so a missing
    // parent fails the setup of the walk.
    while let Some(s) = walk.next_shown().map_err(|id| {
        let setup = walk.traverse_failure().is_some();
        walk_failed(walk, id, setup)
    })? {
        if !s.boundary {
            list.push(s.id);
        }
    }
    let cands = bisect::from_walk(
        walk,
        &list,
        opts.walk.first_parent,
        opts.walk.simplify_merges,
    );
    let found = bisect::find(&cands, opts.bisect_all);
    let all = bisect::counted(&cands);
    let listed: HashSet<ObjectId> = list.iter().copied().collect();
    if opts.bisect_all {
        let mut order = bisect::sorted(&cands, &found.weights);
        let first = order.first().copied();
        if opts.walk.reverse {
            order.reverse();
        }
        let filter = decorate::Filter {
            clear: true,
            ..Default::default()
        };
        p.decorations = Some(decorate::load(p.repo, &filter));
        p.decorate = true;
        // Nothing counts, but commits are listed: git shows the last one
        // with the decorations, without a distance.
        if order.is_empty()
            && !list.is_empty()
            && opts.walk.sparse
            && !opts.bisect_vars
            && let Some(last) = walk.collected().last().copied()
        {
            let s = Shown {
                id: last,
                boundary: false,
                side: None,
                same: false,
            };
            p.deco_only = true;
            p.commit(walk, &s)?;
            p.deco_only = false;
            p.flush();
            return Ok(0);
        }
        let printed: Vec<ObjectId> = order.iter().map(|&i| cands[i].id).collect();
        for i in order {
            p.dist = Some(bisect::distance(found.weights[i], all));
            let s = Shown {
                id: cands[i].id,
                boundary: false,
                side: None,
                same: false,
            };
            p.commit(walk, &s)?;
        }
        p.dist = None;
        bisect_boundary(p, walk, &printed)?;
        if opts.bisect_vars {
            let Some(i) = first.or(found.best) else {
                p.flush();
                return Ok(1);
            };
            p.out.extend_from_slice(b"------\n");
            bisect_vars(p, &cands[i].id, bisect::Vars::new(found.weights[i], all));
        }
        p.flush();
        return Ok(0);
    }
    let Some(best) = found.best else {
        // Path limiting left nothing to count: git still names the last
        // commit it walked, with every number at -1.
        if opts.bisect_vars
            && !(opts.walk.simplify_merges && list.is_empty() && walk.has_excluded())
            && let Some(last) = walk.collected().last()
        {
            bisect_vars(p, last, bisect::Vars::new(0, 0));
            p.flush();
            return Ok(0);
        }
        if opts.count {
            p.out.extend_from_slice(b"0\n");
        }
        p.flush();
        return Ok(if opts.bisect_vars { 1 } else { 0 });
    };
    if opts.bisect_vars {
        bisect_vars(
            p,
            &cands[best].id,
            bisect::Vars::new(found.weights[best], all),
        );
    } else if opts.count {
        // The chosen commit is shown unless path limiting hides it.
        p.out
            .extend_from_slice(if listed.contains(&cands[best].id) {
                b"1\n"
            } else {
                b"0\n"
            });
    } else if listed.contains(&cands[best].id) {
        let s = Shown {
            id: cands[best].id,
            boundary: false,
            side: None,
            same: false,
        };
        p.commit(walk, &s)?;
        bisect_boundary(p, walk, &[cands[best].id])?;
    }
    p.flush();
    Ok(0)
}

/// `--boundary` with `--bisect*`: after the chosen commits come the parents
/// of the commits shown that are not shown themselves.
fn bisect_boundary(
    p: &mut Printer<'_, '_>,
    walk: &mut Walk<Commits<'_, '_>>,
    shown: &[ObjectId],
) -> Result<(), Die> {
    if !p.opts.walk.boundary || p.opts.count {
        return Ok(());
    }
    let mut seen: HashSet<ObjectId> = shown.iter().copied().collect();
    let mut order: Vec<ObjectId> = Vec::new();
    for id in shown {
        let parents = match p.repo.read_commit(id) {
            Some((c, _)) => p.repo.parents(id, &c),
            None => Vec::new(),
        };
        for parent in parents {
            if seen.insert(parent) {
                order.push(parent);
            }
        }
    }
    // The reference prepends each one to a list: last found, first shown.
    order.reverse();
    // Then the list is sorted topologically (a commit before its parents;
    // the last one made ready is taken next, the first of the list
    // first), as the log's graph order does.
    let order = {
        let index: HashMap<ObjectId, usize> =
            order.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let parents: Vec<Vec<usize>> = order
            .iter()
            .map(|id| {
                let ps = match walk.simplified_parents(id) {
                    Some(ps) => ps.to_vec(),
                    None => match p.repo.read_commit(id) {
                        Some((c, _)) => p.repo.parents(id, &c),
                        None => Vec::new(),
                    },
                };
                let mut idx: Vec<usize> = Vec::new();
                for q in &ps {
                    if let Some(&j) = index.get(q)
                        && !idx.contains(&j)
                    {
                        idx.push(j);
                    }
                }
                idx
            })
            .collect();
        let mut pending = vec![0usize; order.len()];
        for ps in &parents {
            for &j in ps {
                pending[j] += 1;
            }
        }
        let mut stack: Vec<usize> = (0..order.len())
            .rev()
            .filter(|&i| pending[i] == 0)
            .collect();
        let mut sorted = Vec::with_capacity(order.len());
        while let Some(i) = stack.pop() {
            sorted.push(order[i]);
            for &j in &parents[i] {
                pending[j] -= 1;
                if pending[j] == 0 {
                    stack.push(j);
                }
            }
        }
        if sorted.len() == order.len() {
            sorted
        } else {
            order
        }
    };
    for id in order {
        let s = Shown {
            id,
            boundary: true,
            side: None,
            same: false,
        };
        p.deco_only = p.decorate;
        let r = p.commit(walk, &s);
        p.deco_only = false;
        r?;
    }
    Ok(())
}

/// The shell assignments of `--bisect-vars`.
fn bisect_vars(p: &mut Printer<'_, '_>, id: &ObjectId, v: bisect::Vars) {
    let text = format!(
        "bisect_rev='{}'\nbisect_nr={}\nbisect_good={}\nbisect_bad={}\nbisect_all={}\nbisect_steps={}\n",
        id.to_hex(),
        v.nr,
        v.good,
        v.bad,
        v.all,
        v.steps
    );
    p.out.extend_from_slice(text.as_bytes());
}

fn run_objects(
    p: &mut Printer<'_, '_>,
    walk: &mut Walk<Commits<'_, '_>>,
    resolved: &Resolved,
    mode: ObjectsMode,
    pathspec: Option<rgit_pathspec::Pathspec>,
    tracker: &missing::Shared,
) -> Result<i32, Die> {
    let r = list_objects(p, walk, resolved, mode, pathspec, tracker);
    if r.is_err() {
        // What was listed before the error is still printed.
        p.flush();
    }
    r
}

fn list_objects(
    p: &mut Printer<'_, '_>,
    walk: &mut Walk<Commits<'_, '_>>,
    resolved: &Resolved,
    mode: ObjectsMode,
    pathspec: Option<rgit_pathspec::Pathspec>,
    tracker: &missing::Shared,
) -> Result<i32, Die> {
    let repo = p.repo;
    let walk_error = |id: ObjectId| Die::Fatal(msg::bad_object(&id.to_hex()));
    // The root tree of each commit is taken as the commit comes out of
    // the walk, while its content is still in the cache of recent
    // objects: looked up after the walk, every commit would be read
    // (inflated) a second time.
    let mut shown = Vec::new();
    while let Some(s) = walk.next_shown().map_err(|id| walk_die(walk, id))? {
        let tree = if s.boundary {
            None
        } else {
            repo.tree_of(&s.id)
        };
        shown.push((s, tree));
    }
    let filter = missing::object_filter(repo, p.opts)?;
    let filtered = filter.is_some();
    let filter_provided = p.opts.filter_provided;
    let verify = p.opts.verify_objects;
    if verify {
        // The objects named on the command line are checked before
        // anything is listed.
        for (id, _, source) in &resolved.tips {
            if missing::verify(repo, id)? == Some(false) {
                missing::report_mismatch(id);
                return Err(Die::Fatal(msg::bad_object(source)));
            }
        }
    }
    // The first fatal error of `--verify-objects` while listing.
    let failed: std::cell::RefCell<Option<Die>> = std::cell::RefCell::new(None);
    let mut lister = ObjectLister::new(missing::Trees {
        repo,
        missing: tracker.clone(),
        unlisted: false,
        tip: false,
    });
    lister.set_depth_limit(
        crate::repo_objects::max_tree_depth(repo.config)?,
        Box::new(|| Die::Fatal(crate::messages::objects::TREE_DEPTH_EXCEEDED.to_string())),
    );
    if let Some(f) = filter {
        lister.set_object_filter(f);
        lister.set_skip_hook(Box::new(|path| {
            rgit_trace::trace!(
                rgit_trace::TRACE,
                "{}",
                msg::skipping_tree(&String::from_utf8_lossy(path))
            );
        }));
    }
    if let Some(ps) = &pathspec {
        let ps = ps.clone();
        lister.set_filter(Box::new(move |path, tree| {
            if tree {
                ps.dir_interest(path) != rgit_pathspec::DirInterest::None
            } else {
                ps.matches(path)
            }
        }));
    }
    for id in tracker.borrow().excluded_objects() {
        lister.exclude(&id);
    }
    let edges = walk.edges();
    for e in &edges {
        if let Some(tree) = repo.tree_of(e) {
            lister.exclude_tree(&tree)?;
        }
    }
    for (id, kind) in &resolved.excluded {
        match kind {
            ObjectKind::Tree => lister.exclude_tree(id)?,
            _ => lister.exclude(id),
        }
    }
    let mut count = 0usize;
    // `--progress=<header>`: the meter is brought up to date at the end;
    // it shows only when listing took longer than the progress delay.
    let progress = p.opts.progress.as_deref().map(|title| {
        rgit_progress::Progress::start_delayed(title, 0, &crate::callbacks::meters(true))
    });
    let counting = p.opts.count;
    let missing_only = p.opts.missing_only;
    let quiet_objects = counting || missing_only;
    if mode.edge && !counting {
        for e in &edges {
            p.out.push(b'-');
            p.out.extend_from_slice(e.to_hex().as_bytes());
            p.out.push(b'\n');
        }
    }
    // Commits named on the command line are shown whatever the filter
    // says, unless `--filter-provided-objects`.
    let tips: std::collections::HashSet<ObjectId> = resolved
        .commits
        .iter()
        .filter(|(_, negative, _)| !negative)
        .map(|(id, _, _)| *id)
        .collect();
    // The root trees of the listed commits are filtered even when they are
    // named on the command line too (all of them before the objects named
    // there, unless trees are listed commit by commit).
    if filtered && !mode.in_commit_order {
        for (s, tree) in &shown {
            if let (false, Some(tree)) = (s.boundary, tree) {
                lister.mark_not_given(tree);
            }
        }
    }
    let mut pending_done = false;
    let list_pending = |p: &mut Printer<'_, '_>,
                        lister: &mut ObjectLister<missing::Trees<'_, '_>>,
                        count: &mut usize|
     -> Result<(), Die> {
        for obj in &resolved.pending {
            let mut emit = |id: &ObjectId, name: &[u8]| {
                if verify {
                    missing::verify_listed(repo, id, &failed);
                    if failed.borrow().is_some() {
                        return;
                    }
                }
                *count += 1;
                if !quiet_objects {
                    p.object(id, name);
                }
            };
            match obj.kind {
                ObjectKind::Tree => {
                    let as_given = !filter_provided;
                    lister.list_provided_tree(&obj.id, &obj.name, &mut emit, as_given)?;
                }
                ObjectKind::Blob => {
                    lister.list_provided_blob(&obj.id, &obj.name, &mut emit, filter_provided)?;
                }
                kind => {
                    let passes =
                        !filter_provided || lister.object_filter().is_none_or(|f| f.shows(kind));
                    if passes && lister.take(&obj.id) {
                        emit(&obj.id, &obj.name);
                    }
                }
            }
            if let Some(e) = failed.take() {
                return Err(e);
            }
        }
        Ok(())
    };
    let mut trees = Vec::new();
    for (s, tree) in &shown {
        let show_commit = !filtered
            || (tips.contains(&s.id) && !filter_provided)
            || lister
                .object_filter()
                .is_none_or(|f| f.shows(ObjectKind::Commit));
        if show_commit {
            count += 1;
            if !quiet_objects {
                p.commit(walk, s)?;
            }
        }
        if s.boundary {
            continue;
        }
        if lister.object_filter().is_some_and(|f| !f.walks_trees()) {
            continue;
        }
        let tree = tree.ok_or_else(|| walk_error(s.id))?;
        if mode.in_commit_order {
            lister.mark_not_given(&tree);
            if !pending_done {
                list_pending(p, &mut lister, &mut count)?;
                pending_done = true;
            }
            lister.list_commit_tree(&tree, &mut |id, name| {
                if verify {
                    missing::verify_listed(repo, id, &failed);
                    if failed.borrow().is_some() {
                        return;
                    }
                }
                count += 1;
                if !quiet_objects {
                    p.object(id, name);
                }
            })?;
            if let Some(e) = failed.take() {
                return Err(e);
            }
        } else {
            trees.push(tree);
        }
    }
    if !pending_done {
        list_pending(p, &mut lister, &mut count)?;
    }
    for tree in trees {
        lister.list_commit_tree(&tree, &mut |id, name| {
            if verify {
                missing::verify_listed(repo, id, &failed);
                if failed.borrow().is_some() {
                    return;
                }
            }
            count += 1;
            if !quiet_objects {
                p.object(id, name);
            }
        })?;
        if let Some(e) = failed.take() {
            return Err(e);
        }
    }
    if let Some(mut meter) = progress {
        meter.set(count as u64);
        meter.stop();
    }
    if counting {
        p.out.extend_from_slice(format!("{count}\n").as_bytes());
    }
    p.finish_usage();
    p.flush();
    let omitted = if p.opts.filter_print_omitted {
        lister.omitted()
    } else {
        Vec::new()
    };
    missing::print_tail(&omitted, &tracker.borrow(), missing_only, p.opts.zero);
    Ok(0)
}

/// Appends `diff` with the graph `g` beside each line, except the output
/// of external diff programs (between the markers of
/// [`crate::diff::output::Output::mark_external`]): git lets them write
/// straight to its output, without a graph (and what they write does not
/// count for the end of the line). Returns whether the last of the
/// other bytes ends a line, `None` without any.
fn graph_diff(out: &mut Vec<u8>, g: &mut graph::Graph, diff: &[u8]) -> Option<bool> {
    let mut own_end = None;
    use crate::diff::output::{EXTERNAL_END, EXTERNAL_START};
    let mut rest = diff;
    while !rest.is_empty() {
        let (drawn, raw, next) = match find(rest, EXTERNAL_START) {
            Some(i) => {
                let after = &rest[i + EXTERNAL_START.len()..];
                let end = find(after, EXTERNAL_END).unwrap_or(after.len());
                let next = after.get(end + EXTERNAL_END.len()..).unwrap_or_default();
                (&rest[..i], &after[..end], next)
            }
            None => (rest, &[][..], &[][..]),
        };
        for line in drawn.split_inclusive(|&b| b == b'\n') {
            out.extend_from_slice(&g.next_line());
            out.extend_from_slice(line);
        }
        if let Some(&last) = drawn.last() {
            own_end = Some(last == b'\n');
        }
        out.extend_from_slice(raw);
        rest = next;
    }
    own_end
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Hand every revision name down to the commits reached through it, in the
/// order a date-ordered walk meets them: the first name to reach a commit
/// stays (`--source`, `%S`).
fn settle_sources(
    repo: &Repo<'_>,
    resolved: &tips::Resolved,
    first_parent: bool,
    map: &mut HashMap<ObjectId, String>,
) {
    use std::cmp::Reverse;
    use std::collections::{BTreeMap, HashSet};
    let mut queue: BTreeMap<(Reverse<i64>, usize), (ObjectId, Vec<ObjectId>)> = BTreeMap::new();
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut seq = 0usize;
    let mut add = |queue: &mut BTreeMap<_, _>, seen: &mut HashSet<ObjectId>, id: ObjectId| {
        if !seen.insert(id) {
            return;
        }
        let Some((commit, data)) = repo.read_commit(&id) else {
            return;
        };
        let time = rgit_object::CommitScan::scan(repo.objects.hash_kind(), &data)
            .ok()
            .and_then(|s| s.committer_time())
            .unwrap_or(0);
        let parents = repo.parents(&id, &commit);
        queue.insert((Reverse(time), seq), (id, parents));
        seq += 1;
    };
    let mut unint: HashSet<ObjectId> = HashSet::new();
    let mut tips: Vec<ObjectId> = Vec::new();
    for (id, negative, _) in &resolved.commits {
        if *negative {
            unint.insert(*id);
        }
        tips.push(*id);
    }
    // The tips enter sorted by date, equal dates in the order given.
    let mut sorted: Vec<(i64, usize, ObjectId)> = Vec::new();
    for (i, id) in tips.iter().enumerate() {
        let time = repo
            .read_commit(id)
            .and_then(|(_, data)| {
                rgit_object::CommitScan::scan(repo.objects.hash_kind(), &data)
                    .ok()
                    .and_then(|s| s.committer_time())
            })
            .unwrap_or(0);
        sorted.push((time, i, *id));
    }
    sorted.sort_by_key(|(t, i, _)| (Reverse(*t), *i));
    for (_, _, id) in sorted {
        add(&mut queue, &mut seen, id);
    }
    while let Some((_, (id, parents))) = queue.pop_first() {
        let excluded = unint.contains(&id);
        let source = map.get(&id).cloned();
        let take = if first_parent { 1 } else { parents.len() };
        for p in parents.into_iter().take(take) {
            if excluded {
                // Excluded commits hand down no names, only the exclusion.
                unint.insert(p);
            } else if let Some(source) = &source {
                map.entry(p).or_insert_with(|| source.clone());
            }
            add(&mut queue, &mut seen, p);
        }
    }
}

/// Whether a user format can show a name or address through the mailmap:
/// `%aN`, `%aE`, `%aL`, the same for the committer, `%gN` and `%gE`, also
/// behind the `+`, `-` and space modifiers.
fn format_maps_idents(format: &[u8]) -> bool {
    format.iter().enumerate().any(|(i, &b)| {
        if b != b'%' {
            return false;
        }
        let mut rest = &format[i + 1..];
        if let [b'+' | b'-' | b' ', tail @ ..] = rest {
            rest = tail;
        }
        matches!(rest, [b'a' | b'c' | b'g', b'N' | b'E' | b'L', ..])
    })
}

/// Whether a user format can show decorations: `%d`, `%D` or `%(decorate...)`,
/// also behind the `+`, `-` and space modifiers (`%+d`).
fn format_decorates(format: &[u8]) -> bool {
    format.iter().enumerate().any(|(i, &b)| {
        if b != b'%' {
            return false;
        }
        let mut rest = &format[i + 1..];
        if let [b'+' | b'-' | b' ', tail @ ..] = rest {
            rest = tail;
        }
        matches!(rest.first(), Some(b'd' | b'D')) || rest.starts_with(b"(decorate")
    })
}

#[cfg(test)]
mod tests {
    use super::{CompactStore, HEAD_BYTES, compact, compact_head, write_header};

    #[test]
    fn compact_keeps_parents_and_subject() {
        let data = b"tree 1111111111111111111111111111111111111111\n\
parent 2222222222222222222222222222222222222222\n\
author A <a@b> 1 +0000\ncommitter A <a@b> 1 +0000\n\
gpgsig -----BEGIN-----\n parent 3333\n -----END-----\n\n\
\n  \nFirst line\nsecond line \n \t\nbody\n";
        let cut = compact(data).unwrap();
        assert_eq!(
            cut,
            b"tree 1111111111111111111111111111111111111111\n\
parent 2222222222222222222222222222222222222222\n\n\n  \nFirst line\nsecond line \n"
        );
        let full = rgit_object::Commit::parse(rgit_hash::HashKind::Sha1, data).unwrap();
        let kept = rgit_object::Commit::parse(rgit_hash::HashKind::Sha1, &cut).unwrap();
        assert_eq!(
            rgit_porcelain::pretty::message_subject(full.message()),
            rgit_porcelain::pretty::message_subject(kept.message())
        );
        assert_eq!(full.parents().unwrap(), kept.parents().unwrap());
        assert!(compact(b"tree 1\nencoding latin1\n\nx\n").is_none());
        assert!(compact(b"tree 1\n").is_none());
    }

    #[test]
    fn first_bytes_are_tried_while_they_are_mostly_enough() {
        let mut store = CompactStore::default();
        // Not without the knob.
        store.read_heads(false, false);
        assert_eq!(store.first(HEAD_BYTES), 0);
        store.read_heads(false, true);
        // Enough for nine of ten commits: every commit is tried.
        for i in 0..1000 {
            let first = store.first(HEAD_BYTES);
            assert_eq!(first, HEAD_BYTES, "commit {i}");
            store.note_first(first, i % 10 != 0);
        }
        // Never enough: soon only every sixteenth commit is tried.
        let mut tried = 0;
        for _ in 0..1600 {
            let first = store.first(HEAD_BYTES);
            tried += usize::from(first != 0);
            store.note_first(first, false);
        }
        assert!((100..=120).contains(&tried), "{tried}");
        // Enough again: every commit is tried again after a while.
        let mut tried = 0;
        for _ in 0..1600 {
            let first = store.first(HEAD_BYTES);
            tried += usize::from(first != 0);
            store.note_first(first, true);
        }
        assert!(tried > 1000, "{tried}");
        assert_eq!(store.first(HEAD_BYTES), HEAD_BYTES);
    }

    #[test]
    fn compact_head_is_certain_from_the_end_of_the_first_paragraph() {
        let data: &[u8] = b"tree 1111111111111111111111111111111111111111\n\
parent 2222222222222222222222222222222222222222\n\
author A <a@b> 1 +0000\ncommitter A <a@b> 1 +0000\n\n\
\nFirst line\nsecond line\n \t\nbody\n\nmore\n";
        let whole = compact(data).unwrap();
        let end = super::find(data, b" \t\n").unwrap() + 3;
        for cut_at in 0..=data.len() {
            match compact_head(&data[..cut_at]) {
                // Certain: the cut of the whole commit.
                Some((cut, true)) => {
                    assert!(cut_at >= end, "{cut_at}");
                    assert_eq!(cut, whole, "{cut_at}");
                }
                Some((_, false)) => assert!(cut_at < end, "{cut_at}"),
                // The headers are not complete.
                None => assert!(cut_at < super::find(data, b"\n\n").unwrap() + 2),
            }
        }
        // A message of one paragraph ends with the commit.
        let single = b"tree 1\n\nsubject\ngoes on\n";
        assert_eq!(compact_head(single), Some((single.to_vec(), false)));
        // The headers decide about the encoding: all of them are needed.
        assert!(compact_head(b"tree 1\nencoding latin1\n\nx\n\ny\n").is_none());
        assert!(compact_head(b"tree 1\nauthor A <a@b> 1 +0000\n").is_none());
    }

    #[test]
    fn header_indents_every_message_line() {
        let mut out = Vec::new();
        write_header(&mut out, b"tree t\n\nsubj\n\n\tbody\n");
        assert_eq!(out, b"tree t\n\n    subj\n    \n    \tbody\n\0");
    }
}
