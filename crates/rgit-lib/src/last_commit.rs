// SPDX-License-Identifier: MIT
//! The last commit per entry of a directory: what a forge shows next to
//! each file of a tree page ([`Repository::last_commits`]).
//!
//! One walk answers for all entries. It simulates `git log -1 <commit> --
//! <dir>/<entry>` for every entry at once: each commit carries the set of
//! entries still looking for their commit, the trees of the directory are
//! compared with each parent once for all of them (an unchanged subtree
//! id settles every entry at once), and the changed-path Bloom filters of
//! the commit-graph settle commits that did not touch the directory.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::rc::Rc;
use std::time::{Duration, Instant};

use bstr::{BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_object::ObjectKind as RawKind;
use rgit_porcelain::bloom::{BloomAnswer, BloomFilter};

use crate::{Cancel, EntryMode, Error, Repository, Result, Tree, messages};

/// What [`Repository::last_commits`] may do besides finding the commits.
///
/// ```
/// use std::time::Duration;
///
/// let options = rgit::LastCommitOptions::new().time_budget(Duration::from_millis(200));
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct LastCommitOptions {
    cancel: Option<Cancel>,
    time_budget: Option<Duration>,
    names: Option<Vec<BString>>,
}

impl LastCommitOptions {
    /// Default options: no budget, no cancel token.
    #[must_use]
    pub fn new() -> LastCommitOptions {
        LastCommitOptions::default()
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled (checked
    /// between commits).
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> LastCommitOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Only answer for the entries called `names` (matched literally; a
    /// name that is not in the directory is left out). The result has
    /// just these entries, in tree order, and the walk ends as soon as
    /// all of them have their commit, which is much earlier than for the
    /// whole directory when they were changed recently.
    #[must_use]
    pub fn names<I, N>(mut self, names: I) -> LastCommitOptions
    where
        I: IntoIterator<Item = N>,
        N: AsRef<[u8]>,
    {
        self.names = Some(names.into_iter().map(|n| n.as_ref().into()).collect());
        self
    }

    /// Stop after about `budget` of walking and return what was found:
    /// the entries not settled yet have no commit
    /// ([`LastCommits::complete`] is `false`).
    #[must_use]
    pub fn time_budget(mut self, budget: Duration) -> LastCommitOptions {
        self.time_budget = Some(budget);
        self
    }
}

/// One entry of the directory and the commit that last changed it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LastCommitEntry {
    /// The name of the entry (one path component).
    pub name: BString,
    /// What the entry is at the commit asked about.
    pub mode: EntryMode,
    /// The object the entry points to at the commit asked about.
    pub id: ObjectId,
    /// The commit `git log -1 <commit> -- <dir>/<name>` shows; `None`
    /// when the time budget ran out before the walk got there.
    pub commit: Option<ObjectId>,
}

/// The result of [`Repository::last_commits`]: the entries of the
/// directory in tree order.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LastCommits {
    /// The entries of the directory, each with its last commit.
    pub entries: Vec<LastCommitEntry>,
    /// Every entry has its commit. `false` after the time budget ran out.
    pub complete: bool,
    /// How many commits the walk looked at.
    pub commits_visited: u64,
    /// How many pairs of directory trees the walk compared (the others
    /// were settled by an equal tree id or by a Bloom filter).
    pub trees_compared: u64,
}

impl LastCommits {
    /// The entry called `name`.
    #[must_use]
    pub fn get(&self, name: impl AsRef<[u8]>) -> Option<&LastCommitEntry> {
        let name = name.as_ref();
        self.entries.iter().find(|e| e.name.as_bytes() == name)
    }
}

/// A set of entry numbers.
#[derive(Clone, PartialEq, Eq, Default)]
struct Bits(Vec<u64>);

impl Bits {
    fn full(n: usize) -> Bits {
        let mut words = vec![!0u64; n.div_ceil(64)];
        if n % 64 != 0 {
            if let Some(last) = words.last_mut() {
                *last = (1u64 << (n % 64)) - 1;
            }
        }
        Bits(words)
    }

    fn empty_like(&self) -> Bits {
        Bits(vec![0; self.0.len()])
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }

    fn set(&mut self, i: usize) {
        if let Some(w) = self.0.get_mut(i / 64) {
            *w |= 1 << (i % 64);
        }
    }

    fn clear(&mut self, i: usize) {
        if let Some(w) = self.0.get_mut(i / 64) {
            *w &= !(1 << (i % 64));
        }
    }

    fn len(&self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }

    fn word(&self, i: usize) -> u64 {
        self.0.get(i).copied().unwrap_or(0)
    }

    fn and(&self, other: &Bits) -> Bits {
        Bits(
            self.0
                .iter()
                .enumerate()
                .map(|(i, a)| a & other.word(i))
                .collect(),
        )
    }

    fn and_not(&self, other: &Bits) -> Bits {
        Bits(
            self.0
                .iter()
                .enumerate()
                .map(|(i, a)| a & !other.word(i))
                .collect(),
        )
    }

    fn or_with(&mut self, other: &Bits) {
        if self.0.len() < other.0.len() {
            self.0.resize(other.0.len(), 0);
        }
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a |= b;
        }
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(wi, &w)| {
            (0..64)
                .filter(move |b| w >> b & 1 == 1)
                .map(move |b| wi * 64 + b)
        })
    }
}

/// A commit as the walk needs it.
struct Info {
    tree: ObjectId,
    parents: Vec<ObjectId>,
    time: i64,
}

/// What the walk knows of one commit.
struct Node {
    /// While the commit is waiting in the queue or being compared.
    info: Option<Info>,
    /// Entries that arrived and wait to be processed (empty: not queued).
    pending: Bits,
    /// Entries already processed at this commit.
    done: Rc<Bits>,
    /// The id of the directory's tree in this commit, once known.
    dir: Option<Option<ObjectId>>,
}

const TREE_CACHE: usize = 512;
const STEP_CACHE: usize = 1 << 17;
/// Entries up to this many get a Bloom check of their own.
const ENTRY_BLOOM_MAX: usize = 16;

struct Walker<'r> {
    repo: &'r Repository,
    components: Vec<Vec<u8>>,
    dir_path: Vec<u8>,
    names: Vec<BString>,
    index: HashMap<Vec<u8>, usize>,
    nodes: HashMap<ObjectId, Node>,
    queue: BinaryHeap<(i64, Reverse<u64>, ObjectId)>,
    seq: u64,
    trees: HashMap<ObjectId, Rc<Tree>>,
    steps: HashMap<(ObjectId, usize), Option<ObjectId>>,
    dir_bloom: Option<BloomFilter>,
    entry_bloom: HashMap<usize, Option<BloomFilter>>,
    result: Vec<Option<ObjectId>>,
    unresolved: Bits,
    trees_compared: u64,
}

impl Walker<'_> {
    fn info(&self, id: &ObjectId) -> Result<Info> {
        let history = self.repo.repo.history();
        match history.graph_commit(&self.repo.odb, id) {
            Ok(Some(c)) => {
                return Ok(Info {
                    tree: c.tree,
                    parents: c.parents,
                    time: c.time,
                });
            }
            Ok(None) => {}
            Err(e) => return Err(crate::log::lookup_error(e)),
        }
        let data = self.repo.read_kind(id, RawKind::Commit)?;
        let bad = |_| Error::corrupt_message(messages::bad_commit(id));
        let commit = rgit_object::Commit::parse(self.repo.object_format(), &data).map_err(bad)?;
        let parents = if history.shallow().contains(id) {
            Vec::new()
        } else if let Some(grafted) = history.grafted_parents(id) {
            grafted.to_vec()
        } else {
            commit.parents().map_err(bad)?
        };
        Ok(Info {
            tree: commit.tree().map_err(bad)?,
            parents,
            time: commit
                .committer()
                .and_then(|c| c.time())
                .map_or(0, |t| t.seconds),
        })
    }

    fn tree(&mut self, id: &ObjectId) -> Result<Rc<Tree>> {
        if let Some(t) = self.trees.get(id) {
            return Ok(t.clone());
        }
        let tree = Rc::new(self.repo.find_tree(id)?);
        if self.trees.len() >= TREE_CACHE {
            self.trees.clear();
        }
        self.trees.insert(*id, tree.clone());
        Ok(tree)
    }

    /// The id of the directory below the root tree `root`.
    fn dir_of(&mut self, root: ObjectId) -> Result<Option<ObjectId>> {
        let mut current = root;
        for depth in 0..self.components.len() {
            let key = (current, depth);
            let next = match self.steps.get(&key) {
                Some(n) => *n,
                None => {
                    let tree = self.tree(&current)?;
                    let n = tree
                        .get(&self.components[depth])
                        .filter(|e| e.mode.is_tree())
                        .map(|e| e.id);
                    if self.steps.len() >= STEP_CACHE {
                        self.steps.clear();
                    }
                    self.steps.insert(key, n);
                    n
                }
            };
            match next {
                Some(n) => current = n,
                None => return Ok(None),
            }
        }
        Ok(Some(current))
    }

    /// Make sure the node of `id` has its commit loaded and the id of
    /// its directory tree computed.
    fn prepare(&mut self, id: &ObjectId) -> Result<Option<ObjectId>> {
        let loaded = self.nodes.get(id).is_some_and(|n| n.info.is_some());
        if !loaded {
            let info = self.info(id)?;
            match self.nodes.get_mut(id) {
                Some(node) => node.info = Some(info),
                None => {
                    self.nodes.insert(
                        *id,
                        Node {
                            info: Some(info),
                            pending: Bits::default(),
                            done: Rc::new(Bits::default()),
                            dir: None,
                        },
                    );
                }
            }
        }
        let known = self.nodes.get(id).and_then(|n| n.dir);
        if let Some(dir) = known {
            return Ok(dir);
        }
        let tree = self
            .nodes
            .get(id)
            .and_then(|n| n.info.as_ref())
            .map(|i| i.tree);
        let dir = match tree {
            Some(t) => self.dir_of(t)?,
            None => None,
        };
        if let Some(node) = self.nodes.get_mut(id) {
            node.dir = Some(dir);
        }
        Ok(dir)
    }

    /// Entries of `bits` arrive at commit `id`.
    fn enqueue(&mut self, id: &ObjectId, bits: &Bits) -> Result<()> {
        self.prepare(id)?;
        let Some(node) = self.nodes.get_mut(id) else {
            return Ok(());
        };
        let add = bits.and_not(&node.done);
        let add = add.and(&self.unresolved);
        if add.is_empty() {
            return Ok(());
        }
        let was_queued = !node.pending.is_empty();
        if node.pending.0.is_empty() {
            node.pending = add;
        } else {
            node.pending.or_with(&add);
        }
        if !was_queued {
            let time = node.info.as_ref().map_or(0, |i| i.time);
            self.seq += 1;
            self.queue.push((time, Reverse(self.seq), *id));
        }
        Ok(())
    }

    /// The entries of `remaining` that differ between the directory trees
    /// `a` and `b` (either may be missing: an empty directory).
    fn changed(&mut self, a: Option<ObjectId>, b: Option<ObjectId>, size: usize) -> Result<Bits> {
        self.trees_compared += 1;
        let ta = match a {
            Some(id) => Some(self.tree(&id)?),
            None => None,
        };
        let tb = match b {
            Some(id) => Some(self.tree(&id)?),
            None => None,
        };
        let mut out = Bits::full(size).empty_like();
        let mut ia = ta.as_ref().map(|t| t.iter());
        let mut ib = tb.as_ref().map(|t| t.iter());
        let mut ea = ia.as_mut().and_then(Iterator::next);
        let mut eb = ib.as_mut().and_then(Iterator::next);
        let key = |name: &[u8], mode: EntryMode| {
            name.iter()
                .copied()
                .chain(mode.is_tree().then_some(b'/'))
                .collect::<Vec<u8>>()
        };
        let mark = |name: &[u8], out: &mut Bits| {
            if let Some(&i) = self.index.get(name) {
                out.set(i);
            }
        };
        loop {
            match (ea, eb) {
                (None, None) => break,
                (Some(x), None) => {
                    mark(x.name, &mut out);
                    ea = ia.as_mut().and_then(Iterator::next);
                }
                (None, Some(y)) => {
                    mark(y.name, &mut out);
                    eb = ib.as_mut().and_then(Iterator::next);
                }
                (Some(x), Some(y)) => {
                    let (kx, ky) = (key(x.name, x.mode), key(y.name, y.mode));
                    match kx.cmp(&ky) {
                        std::cmp::Ordering::Less => {
                            mark(x.name, &mut out);
                            ea = ia.as_mut().and_then(Iterator::next);
                        }
                        std::cmp::Ordering::Greater => {
                            mark(y.name, &mut out);
                            eb = ib.as_mut().and_then(Iterator::next);
                        }
                        std::cmp::Ordering::Equal => {
                            if x.mode != y.mode || x.id != y.id {
                                mark(x.name, &mut out);
                            }
                            ea = ia.as_mut().and_then(Iterator::next);
                            eb = ib.as_mut().and_then(Iterator::next);
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Settle with the commit-graph's filters: which of `remaining` the
    /// commit `id` leaves alone compared with its first parent `parent`.
    fn bloom_same(&mut self, id: &ObjectId, parent: &ObjectId, remaining: &Bits) -> Bits {
        let objects = self.repo.objects();
        let graph = objects.commit_graph();
        let mut same = remaining.empty_like();
        let mut diags = Vec::new();
        if let Some(filter) = &mut self.dir_bloom {
            if filter.check(graph, id, Some(parent), &mut diags) == BloomAnswer::DefinitelyNot {
                self.repo
                    .push_diagnostics(diags.into_iter().map(crate::history::bloom_diagnostic));
                return remaining.clone();
            }
        }
        if remaining.len() <= ENTRY_BLOOM_MAX {
            if let Some(g) = graph {
                for i in remaining.iter() {
                    let slot = self.entry_bloom.entry(i).or_insert_with(|| {
                        let mut path = self.dir_path.clone();
                        path.extend_from_slice(&self.names[i]);
                        BloomFilter::for_path(g, &path)
                    });
                    if let Some(filter) = slot {
                        if filter.check(graph, id, Some(parent), &mut diags)
                            == BloomAnswer::DefinitelyNot
                        {
                            same.set(i);
                        }
                    }
                }
            }
        }
        self.repo
            .push_diagnostics(diags.into_iter().map(crate::history::bloom_diagnostic));
        same
    }

    /// Process commit `id` for the entries that wait there.
    fn visit(&mut self, id: &ObjectId) -> Result<()> {
        let Some(node) = self.nodes.get_mut(id) else {
            return Ok(());
        };
        let pending = std::mem::take(&mut node.pending);
        let todo = pending.and(&self.unresolved);
        let mut done = (*node.done).clone();
        done.or_with(&pending);
        let done = Rc::new(done);
        node.done = done;
        if todo.is_empty() {
            return Ok(());
        }
        let dir = self.prepare(id)?;
        let parents = match self.nodes.get(id).and_then(|n| n.info.as_ref()) {
            Some(i) => i.parents.clone(),
            None => Vec::new(),
        };
        let mut remaining = todo;
        let mut follows: Vec<(ObjectId, Bits)> = Vec::new();
        for (n, parent) in parents.iter().enumerate() {
            if remaining.is_empty() {
                break;
            }
            let mut same =
                if n == 0 && (self.dir_bloom.is_some() || remaining.len() <= ENTRY_BLOOM_MAX) {
                    self.bloom_same(id, parent, &remaining)
                } else {
                    remaining.empty_like()
                };
            let left = remaining.and_not(&same);
            if !left.is_empty() {
                let pdir = self.prepare(parent)?;
                if pdir == dir {
                    same = remaining.clone();
                } else {
                    let changed = self.changed(dir, pdir, self.names.len())?;
                    same.or_with(&left.and_not(&changed));
                }
            }
            if !same.is_empty() {
                remaining = remaining.and_not(&same);
                follows.push((*parent, same));
            }
        }
        // Not the same as any parent (or a root commit): the commit is
        // the answer for what is left.
        for i in remaining.iter() {
            self.result[i] = Some(*id);
            self.unresolved.clear(i);
        }
        if let Some(node) = self.nodes.get_mut(id) {
            node.info = None;
            node.dir = None;
        }
        for (parent, bits) in follows {
            self.enqueue(&parent, &bits)?;
        }
        Ok(())
    }
}

impl Repository {
    /// For every entry of the directory `dir` at `commit`, the commit that
    /// last changed it: what `git log -1 <commit> -- <dir>/<entry>` shows
    /// (history simplified the default way: at a merge only the first
    /// parent the entry is unchanged from is followed), for all entries in
    /// one walk. `dir` is a path from the top of the repository (`""` or
    /// `"/"` for the root); the entries are those of the tree, names are
    /// matched literally.
    ///
    /// The walk compares the tree of the directory with its parents
    /// (equal tree ids settle all entries at once), uses the changed-path
    /// Bloom filters of the commit-graph when it has them, and ends as
    /// soon as every entry has its commit. With a
    /// [time budget](LastCommitOptions::time_budget) it returns what it
    /// has when the time is up; the other entries have no commit.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use std::time::Duration;
    ///
    /// let repo = rgit::Repository::open(".")?;
    /// let head = repo.rev_parse("HEAD")?;
    /// let options = rgit::LastCommitOptions::new().time_budget(Duration::from_secs(2));
    /// let last = repo.last_commits(&head, "src", options)?;
    /// for entry in &last.entries {
    ///     match entry.commit {
    ///         Some(id) => println!("{} {:.7}", entry.name, id),
    ///         None => println!("{} (not found in time)", entry.name),
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::PathNotFound`] if `dir` is not a directory of `commit`,
    /// [`Error::InvalidArgument`] for a path with empty, `.` or `..`
    /// components, [`Error::ObjectNotFound`] and [`Error::Corrupt`] for
    /// missing or damaged objects, [`Error::Cancelled`] when the token is
    /// cancelled.
    pub fn last_commits(
        &self,
        commit: &ObjectId,
        dir: impl AsRef<[u8]>,
        options: LastCommitOptions,
    ) -> Result<LastCommits> {
        let started = Instant::now();
        let dir = dir.as_ref();
        let trimmed = dir.trim_with(|c| c == '/');
        let components: Vec<Vec<u8>> = if trimmed.is_empty() {
            Vec::new()
        } else {
            trimmed.split(|&b| b == b'/').map(<[u8]>::to_vec).collect()
        };
        if components
            .iter()
            .any(|c| c.is_empty() || c == b"." || c == b"..")
        {
            return Err(Error::InvalidArgument {
                argument: dir.to_str_lossy().into_owned(),
                message: "the path must not have empty, `.` or `..` components".into(),
            });
        }
        let mut dir_path = components.join(&b'/');
        if !dir_path.is_empty() {
            dir_path.push(b'/');
        }
        let mut walker = Walker {
            repo: self,
            components,
            dir_path,
            names: Vec::new(),
            index: HashMap::new(),
            nodes: HashMap::new(),
            queue: BinaryHeap::new(),
            seq: 0,
            trees: HashMap::new(),
            steps: HashMap::new(),
            dir_bloom: None,
            entry_bloom: HashMap::new(),
            result: Vec::new(),
            unresolved: Bits::default(),
            trees_compared: 0,
        };
        let start = walker.info(commit)?;
        let Some(dir_id) = walker.dir_of(start.tree)? else {
            return Err(Error::PathNotFound {
                path: dir.into(),
                message: format!("path '{}' is not a directory in {commit}", dir.as_bstr()),
            });
        };
        let tree = walker.tree(&dir_id)?;
        let mut entries = Vec::new();
        for entry in tree.iter() {
            walker.index.insert(entry.name.to_vec(), entries.len());
            walker.names.push(entry.name.to_owned());
            entries.push(LastCommitEntry {
                name: entry.name.to_owned(),
                mode: entry.mode,
                id: entry.id,
                commit: None,
            });
        }
        let count = entries.len();
        walker.result = vec![None; count];
        let mut wanted = Bits::full(count);
        if let Some(names) = &options.names {
            wanted = wanted.empty_like();
            for name in names {
                if let Some(&i) = walker.index.get(name.as_bytes()) {
                    wanted.set(i);
                }
            }
        }
        walker.unresolved = wanted.clone();
        {
            let objects = self.objects();
            if let Some(g) = objects.commit_graph() {
                if !walker.dir_path.is_empty() {
                    let path = &walker.dir_path[..walker.dir_path.len() - 1];
                    walker.dir_bloom = BloomFilter::for_path(g, path);
                }
            }
        }
        let mut visited = 0u64;
        let mut complete = true;
        if !wanted.is_empty() {
            walker.nodes.insert(
                *commit,
                Node {
                    info: Some(start),
                    pending: Bits::default(),
                    done: Rc::new(Bits::default()),
                    dir: Some(Some(dir_id)),
                },
            );
            walker.enqueue(commit, &wanted)?;
            while !walker.unresolved.is_empty() {
                crate::cancel::check(options.cancel.as_ref())?;
                if let Some(budget) = options.time_budget {
                    if started.elapsed() >= budget {
                        complete = false;
                        break;
                    }
                }
                let Some((_, _, id)) = walker.queue.pop() else {
                    complete = false;
                    break;
                };
                visited += 1;
                walker.visit(&id)?;
            }
        }
        for (entry, found) in entries.iter_mut().zip(&walker.result) {
            entry.commit = *found;
        }
        if options.names.is_some() {
            let keep: std::collections::HashSet<usize> = wanted.iter().collect();
            let mut i = 0;
            entries.retain(|_| {
                i += 1;
                keep.contains(&(i - 1))
            });
        }
        Ok(LastCommits {
            entries,
            complete,
            commits_visited: visited,
            trees_compared: walker.trees_compared,
        })
    }
}
