// SPDX-License-Identifier: MIT
//! Counting commits: [`Repository::count_commits`] (`git rev-list
//! --count`), [`Repository::ahead_behind`] (`git rev-list --left-right
//! --count a...b`) and [`Repository::ahead_behind_many`] (one base against
//! many tips in one walk).
//!
//! Three ways to the answer, the cheapest that applies:
//!
//! 1. **Reachability bitmaps** (`count_commits` without paths, a bitmap in
//!    the repository): the commits of each tip are a stored bitmap or a
//!    short walk down to one, and the count is a popcount.
//! 2. **Generation numbers**: a walk that paints commits with flags, newest
//!    generation first, and stops as soon as nothing in the queue can
//!    change the answer. Commits the commit-graph does not know (newer
//!    than the graph, or no graph at all) get a generation number
//!    computed from their parents, so the walk is exact in every case.
//! 3. **The history walk of [`Repository::log`]**: paths (with git's
//!    default history simplification), and a repository without a
//!    commit-graph for `count_commits`.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use bstr::{BStr, BString};
use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_pack::bitmap::{Bitmap, BitmapIndex};
use rgit_porcelain::revision::History;
use rgit_server::pack_gen::bitmap as pack_bitmap;

use crate::log::lookup_error;
use crate::{Cancel, Error, LogOptions, Repository, Result, messages};

/// The commits [`Repository::count_commits`] counts: revision arguments
/// as `git rev-list` takes them.
///
/// ```
/// let range = rgit::CommitRange::new().rev("v1.0..main").rev("^release");
/// let same = rgit::CommitRange::new().include("main").exclude("v1.0").exclude("release");
/// # let _ = (range, same);
/// ```
#[derive(Debug, Clone, Default)]
pub struct CommitRange {
    revs: Vec<BString>,
}

impl CommitRange {
    /// An empty range; counting it counts the history of `HEAD`.
    #[must_use]
    pub fn new() -> CommitRange {
        CommitRange::default()
    }

    /// Add a revision argument: a revision (`main`, `v1.0`, an object
    /// name) whose history is counted, `^<rev>` to leave out a commit
    /// and its ancestors, or a range (`v1.0..main`, `a...b`).
    #[must_use]
    pub fn rev(mut self, rev: impl AsRef<[u8]>) -> CommitRange {
        self.revs.push(rev.as_ref().into());
        self
    }

    /// Count the history of `rev` (a tip).
    #[must_use]
    pub fn include(self, rev: impl AsRef<[u8]>) -> CommitRange {
        self.rev(rev)
    }

    /// Leave out `rev` and its ancestors (`^rev`).
    #[must_use]
    pub fn exclude(mut self, rev: impl AsRef<[u8]>) -> CommitRange {
        let mut text = BString::from("^");
        text.extend_from_slice(rev.as_ref());
        self.revs.push(text);
        self
    }
}

/// How far a branch is from another: the two counts of `git rev-list
/// --left-right --count`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct Divergence {
    /// Commits the first revision has and the second does not (`left`).
    pub ahead: u64,
    /// Commits the second revision has and the first does not (`right`).
    pub behind: u64,
}

/// The parents of a commit and its generation number, if the commit-graph
/// has one.
struct Loaded {
    parents: Vec<ObjectId>,
    generation: Option<u64>,
}

impl Repository {
    /// The commit `rev` names (tags are peeled).
    fn commit_of(&self, rev: &[u8]) -> Result<ObjectId> {
        let text = &*crate::refs::backend_name(rev);
        self.with_resolver(|resolver| {
            let fail = |e| Repository::revision_error(resolver, text, e);
            let id = resolver.resolve(text).map_err(fail)?;
            resolver.peel_to_commit(&id).map_err(fail)
        })
    }

    /// Parents and generation number of commit `id` as the history sees
    /// them: the commit-graph where it has the commit, else the commit
    /// itself (grafts and shallow boundaries change the parents).
    fn load_commit(&self, history: &History, id: &ObjectId) -> Result<Loaded> {
        match history.graph_commit(&self.odb, id) {
            Ok(Some(c)) => {
                return Ok(Loaded {
                    parents: c.parents,
                    generation: Some(c.generation),
                });
            }
            Ok(None) => {}
            Err(e) => return Err(lookup_error(e)),
        }
        let data = self.read_kind(id, ObjectKind::Commit)?;
        let bad = |_| Error::corrupt_message(messages::bad_commit(id));
        let commit = rgit_object::Commit::parse(self.object_format(), &data).map_err(bad)?;
        let parents = if history.shallow().contains(id) {
            Vec::new()
        } else if let Some(grafted) = history.grafted_parents(id) {
            grafted.to_vec()
        } else {
            commit.parents().map_err(bad)?
        };
        Ok(Loaded {
            parents,
            generation: None,
        })
    }

    /// The number of commits of `range`, as `git rev-list --count <range>
    /// [-- <paths>]` prints it.
    ///
    /// Without paths the count comes from the reachability bitmap of the
    /// repository when it has one (a popcount; counting a whole history
    /// reads a few commits), else from a walk ordered by the generation
    /// numbers of the commit-graph, which stops as soon as everything
    /// left to visit is excluded. With paths the history is simplified
    /// like `git rev-list` does by default: a commit counts when it
    /// changes one of the paths (see [`LogOptions::path`] for the path
    /// syntax and [`LogOptions::full_history`]).
    ///
    /// Without a bitmap and without a commit-graph the walk is the one of
    /// [`Repository::log`]. `rgit commit-graph write` (or
    /// [`Repository::commit_graph_write`]) and `repack --write-bitmap-index`
    /// make this call cheap on big histories.
    ///
    /// The call starts no process and reads no environment; it can run on
    /// a blocking thread of an async runtime. `cancel` ends it with
    /// [`Error::Cancelled`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let all = repo.count_commits(&rgit::CommitRange::new().rev("main"), &[] as &[&str], None)?;
    /// let since = repo.count_commits(&rgit::CommitRange::new().rev("v1.0..main"), &[] as &[&str], None)?;
    /// let touching = repo.count_commits(&rgit::CommitRange::new().rev("main"), &["src"], None)?;
    /// println!("{all} commits, {since} since v1.0, {touching} touch src");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::RevisionNotFound`] or [`Error::Revision`] for a revision
    /// that does not name a commit, [`Error::Corrupt`] or
    /// [`Error::ObjectNotFound`] for a damaged or incomplete history,
    /// [`Error::Cancelled`].
    pub fn count_commits<P: AsRef<[u8]>>(
        &self,
        range: &CommitRange,
        paths: &[P],
        cancel: Option<&Cancel>,
    ) -> Result<u64> {
        let revs: Vec<BString> = if range.revs.is_empty() {
            vec![BString::from("HEAD")]
        } else {
            range.revs.clone()
        };
        if !paths.is_empty() {
            return self.count_with_log(&revs, paths, cancel);
        }
        let mut include = Vec::new();
        let mut exclude = Vec::new();
        for rev in &revs {
            for (id, excluded) in self.rev_argument(BStr::new(rev))? {
                if excluded {
                    exclude.push(id);
                } else {
                    include.push(id);
                }
            }
        }
        if include.is_empty() {
            return Ok(0);
        }
        if let Some(n) = self.count_with_bitmap(&include, &exclude, cancel)? {
            return Ok(n);
        }
        if self.repo.history().commit_graph().is_none() {
            return self.count_with_log::<&str>(&revs, &[], cancel);
        }
        let mut paint = Paint::new(self, 1, false, cancel);
        for id in &include {
            paint.seed(id, Some(0))?;
        }
        for id in &exclude {
            paint.seed(id, None)?;
        }
        paint.run()?;
        Ok(paint.ahead[0])
    }

    /// `count_commits` through the history walk of [`Repository::log`].
    fn count_with_log<P: AsRef<[u8]>>(
        &self,
        revs: &[BString],
        paths: &[P],
        cancel: Option<&Cancel>,
    ) -> Result<u64> {
        let mut options = LogOptions::new();
        for rev in revs {
            options = options.rev(rev);
        }
        for path in paths {
            options = options.path(path);
        }
        if let Some(cancel) = cancel {
            options = options.cancel(cancel.clone());
        }
        let mut n = 0u64;
        for commit in self.log(options)? {
            commit?;
            n += 1;
        }
        Ok(n)
    }

    /// The count from the reachability bitmap; `None` when there is no
    /// usable one or the history is not what the bitmap describes.
    fn count_with_bitmap(
        &self,
        include: &[ObjectId],
        exclude: &[ObjectId],
        cancel: Option<&Cancel>,
    ) -> Result<Option<u64>> {
        let history = self.repo.history();
        // Bitmaps know the commits as stored: grafts and shallow
        // boundaries change them.
        if history.grafts().exists() || !history.shallow().is_empty() {
            return Ok(None);
        }
        let Some(index) = pack_bitmap::open(self.repo.local_packs(), &pack_bitmap::Env::QUIET)
        else {
            return Ok(None);
        };
        let Some(mut wanted) = self.bitmap_reach(&index, include, cancel)? else {
            return Ok(None);
        };
        if !exclude.is_empty() {
            let Some(unwanted) = self.bitmap_reach(&index, exclude, cancel)? else {
                return Ok(None);
            };
            wanted.bits.and_not(&unwanted.bits);
            wanted.outside.retain(|id| !unwanted.outside.contains(id));
        }
        Ok(Some(
            wanted.bits.count() as u64 + wanted.outside.len() as u64,
        ))
    }

    /// The commits reachable from `tips`: as bits of the bitmap, and the
    /// ones the bitmap does not know (newer than it). `None` if the
    /// bitmap cannot answer.
    fn bitmap_reach(
        &self,
        index: &BitmapIndex,
        tips: &[ObjectId],
        cancel: Option<&Cancel>,
    ) -> Result<Option<Reach>> {
        let history = self.repo.history();
        let mut bits = Bitmap::new();
        let mut outside = HashSet::new();
        let mut stack: Vec<ObjectId> = tips.to_vec();
        while let Some(id) = stack.pop() {
            crate::cancel::check(cancel)?;
            match index.position(&id) {
                Some(bit) => {
                    if bits.get(bit) {
                        continue;
                    }
                    match index.commit_bitmap(&id) {
                        Ok(Some(stored)) => {
                            bits.or(&stored);
                            continue;
                        }
                        Ok(None) => {}
                        Err(_) => return Ok(None),
                    }
                    bits.set(bit);
                }
                None => {
                    if !outside.insert(id) {
                        continue;
                    }
                }
            }
            stack.extend(self.load_commit(history, &id)?.parents);
        }
        // The stored bitmaps hold every object: keep the commits.
        bits.and(index.type_bitmap(ObjectKind::Commit));
        Ok(Some(Reach { bits, outside }))
    }

    /// How far revision `a` is from revision `b`, as `git rev-list
    /// --left-right --count a...b` counts: [`Divergence::ahead`] is the
    /// number of commits reachable from `a` and not from `b`,
    /// [`Divergence::behind`] those reachable from `b` and not from `a`.
    ///
    /// The walk is ordered by generation numbers (the commit-graph's, or
    /// computed for commits it does not know) and stops once the two
    /// sides have met.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let d = repo.ahead_behind("feature", "origin/main", None)?;
    /// println!("feature is {} ahead, {} behind", d.ahead, d.behind);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::count_commits`].
    pub fn ahead_behind(
        &self,
        a: impl AsRef<[u8]>,
        b: impl AsRef<[u8]>,
        cancel: Option<&Cancel>,
    ) -> Result<Divergence> {
        let a = self.commit_of(a.as_ref())?;
        let b = self.commit_of(b.as_ref())?;
        let mut result = self.paint_many(&b, &[a], cancel)?;
        Ok(result.remove(0))
    }

    /// `base` against many `tips` in one call: for every tip, how far it
    /// is from `base`. Entry `i` of the result is what
    /// `ahead_behind(tips[i], base)` gives: [`Divergence::ahead`] counts
    /// the commits of the tip that `base` does not have,
    /// [`Divergence::behind`] those of `base` that the tip does not have
    /// (a branch list "3 ahead, 5 behind main").
    ///
    /// All tips share one walk. Every commit carries a bit set with one
    /// bit per tip (the tips it is reachable from) and a flag for `base`;
    /// commits are visited newest generation first, so each is visited
    /// once with its final flags, and the walk ends when every commit left
    /// is reachable from `base` and from all tips. The cost is that of
    /// one `ahead_behind` over the union of the histories between the
    /// tips and their merge bases with `base`, plus a bit set operation
    /// per commit and edge, not N walks.
    ///
    /// Measured (release build, warm cache, commit-graph written, 1,000
    /// branches off commits spread over the default branch): 125 ms on
    /// `git.git` (83,079 commits) and 60 ms on `gitea.git` (22,113
    /// commits); a loop of 1,000 `git rev-list --left-right --count` takes
    /// 40.6 s and 5.4 s, with equal results. Without a commit-graph the
    /// generation numbers of the history are computed first (178 ms on
    /// `gitea.git`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let names = ["feature-a", "feature-b", "origin/topic"];
    /// let counts = repo.ahead_behind_many("origin/main", &names, None)?;
    /// for (name, d) in names.iter().zip(&counts) {
    ///     println!("{name}: {} ahead, {} behind", d.ahead, d.behind);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::count_commits`]; any tip that is not a commit
    /// fails the whole call.
    pub fn ahead_behind_many<T: AsRef<[u8]>>(
        &self,
        base: impl AsRef<[u8]>,
        tips: &[T],
        cancel: Option<&Cancel>,
    ) -> Result<Vec<Divergence>> {
        let base = self.commit_of(base.as_ref())?;
        let tips: Vec<ObjectId> = tips
            .iter()
            .map(|t| self.commit_of(t.as_ref()))
            .collect::<Result<_>>()?;
        self.paint_many(&base, &tips, cancel)
    }

    fn paint_many(
        &self,
        base: &ObjectId,
        tips: &[ObjectId],
        cancel: Option<&Cancel>,
    ) -> Result<Vec<Divergence>> {
        if tips.is_empty() {
            return Ok(Vec::new());
        }
        let mut paint = Paint::new(self, tips.len(), true, cancel);
        for (i, tip) in tips.iter().enumerate() {
            paint.seed(tip, Some(i))?;
        }
        paint.seed(base, None)?;
        paint.run()?;
        Ok((0..tips.len())
            .map(|i| Divergence {
                ahead: paint.ahead[i],
                behind: paint.base_count - paint.both[i],
            })
            .collect())
    }
}

/// What a bitmap query reached.
struct Reach {
    /// The commits the bitmap knows, by bit.
    bits: Bitmap,
    /// The commits it does not know.
    outside: HashSet<ObjectId>,
}

/// One commit of a [`Paint`] walk.
struct Node {
    id: ObjectId,
    /// The parents, until the commit is expanded.
    parent_ids: Vec<ObjectId>,
    generation: u64,
    /// 0: generation not known yet, 1: being computed, 2: known.
    state: u8,
    /// Reachable from the base (an excluded commit).
    base: bool,
    queued: bool,
    done: bool,
}

/// The walk behind the counts: commits are painted with the set of tips
/// they are reachable from and with "reachable from the base", visited
/// from the newest generation down (a commit is visited after all of its
/// children, so its paint is final), and the walk ends when no commit
/// left in the queue can add to a count.
struct Paint<'r> {
    repo: &'r Repository,
    history: &'r History,
    cancel: Option<&'r Cancel>,
    index: HashMap<ObjectId, u32>,
    nodes: Vec<Node>,
    /// Words of the bit set of a node.
    words: usize,
    /// `words` words per node: the tips it is reachable from.
    masks: Vec<u64>,
    /// All tips set.
    full: Vec<u64>,
    heap: BinaryHeap<(u64, Reverse<u32>)>,
    /// Queued, not visited and not stale.
    live: usize,
    /// Whether commits of the base missing from a tip are counted
    /// (otherwise a commit of the base ends its branch of the walk).
    want_behind: bool,
    /// Per tip: commits reachable from it and not from the base.
    ahead: Vec<u64>,
    /// Per tip: commits reachable from it and from the base.
    both: Vec<u64>,
    /// Commits reachable from the base.
    base_count: u64,
}

impl<'r> Paint<'r> {
    fn new(
        repo: &'r Repository,
        tips: usize,
        want_behind: bool,
        cancel: Option<&'r Cancel>,
    ) -> Paint<'r> {
        let words = tips.div_ceil(64).max(1);
        let mut full = vec![0u64; words];
        for bit in 0..tips {
            full[bit / 64] |= 1 << (bit % 64);
        }
        Paint {
            repo,
            history: repo.repo.history(),
            cancel,
            index: HashMap::new(),
            nodes: Vec::new(),
            words,
            masks: Vec::new(),
            full,
            heap: BinaryHeap::new(),
            live: 0,
            want_behind,
            ahead: vec![0; tips],
            both: vec![0; tips],
            base_count: 0,
        }
    }

    /// A node for `id`, with its parents read; the generation number is
    /// only known if the commit-graph has the commit.
    fn add(&mut self, id: &ObjectId) -> Result<u32> {
        let loaded = self.repo.load_commit(self.history, id)?;
        let at = u32::try_from(self.nodes.len())
            .map_err(|_| Error::corrupt_message("more commits than the walk can number"))?;
        self.nodes.push(Node {
            id: *id,
            parent_ids: loaded.parents,
            generation: loaded.generation.unwrap_or(0),
            state: if loaded.generation.is_some() { 2 } else { 0 },
            base: false,
            queued: false,
            done: false,
        });
        self.masks.resize(self.masks.len() + self.words, 0);
        self.index.insert(*id, at);
        Ok(at)
    }

    /// The node of `id` with its generation number known: one more than
    /// the largest of its parents for a commit the commit-graph does not
    /// have (found by a walk down to the commits it has).
    fn ensure(&mut self, id: &ObjectId) -> Result<u32> {
        let at = match self.index.get(id) {
            Some(&at) => at,
            None => self.add(id)?,
        };
        if self.nodes[at as usize].state == 2 {
            return Ok(at);
        }
        let mut stack: Vec<(u32, usize)> = vec![(at, 0)];
        self.nodes[at as usize].state = 1;
        while let Some(&(i, k)) = stack.last() {
            crate::cancel::check(self.cancel)?;
            let parent = self.nodes[i as usize].parent_ids.get(k).copied();
            match parent {
                Some(pid) => {
                    let j = match self.index.get(&pid) {
                        Some(&j) => j,
                        None => self.add(&pid)?,
                    };
                    match self.nodes[j as usize].state {
                        2 => {
                            if let Some(top) = stack.last_mut() {
                                top.1 += 1;
                            }
                        }
                        0 => {
                            self.nodes[j as usize].state = 1;
                            stack.push((j, 0));
                        }
                        _ => {
                            return Err(Error::corrupt_message(format!(
                                "commit {} is its own ancestor",
                                self.nodes[j as usize].id
                            )));
                        }
                    }
                }
                None => {
                    let mut top = 0;
                    for pid in &self.nodes[i as usize].parent_ids {
                        let j = self.index[pid];
                        top = top.max(self.nodes[j as usize].generation);
                    }
                    let node = &mut self.nodes[i as usize];
                    node.generation = top + 1;
                    node.state = 2;
                    stack.pop();
                }
            }
        }
        Ok(at)
    }

    fn mask(&self, i: u32) -> &[u64] {
        let at = i as usize * self.words;
        &self.masks[at..at + self.words]
    }

    /// Nothing more to learn from the ancestors of node `i`: they are
    /// reachable from the base (and, to count what the base has and a tip
    /// lacks, from all tips).
    fn stale(&self, i: u32) -> bool {
        self.nodes[i as usize].base && (!self.want_behind || self.mask(i) == self.full.as_slice())
    }

    /// Paint node `i` (known generation) with `mask` and `base` and queue
    /// it if it is new.
    fn paint(&mut self, i: u32, mask: &[u64], base: bool) {
        let was = self.stale(i);
        let at = i as usize * self.words;
        for (m, add) in self.masks[at..at + self.words].iter_mut().zip(mask) {
            *m |= add;
        }
        self.nodes[i as usize].base |= base;
        let now = self.stale(i);
        let node = &mut self.nodes[i as usize];
        if node.queued {
            if !node.done {
                if was && !now {
                    self.live += 1;
                } else if !was && now {
                    self.live -= 1;
                }
            }
        } else {
            node.queued = true;
            self.heap.push((node.generation, Reverse(i)));
            if !now {
                self.live += 1;
            }
        }
    }

    /// Start the walk at `id`: a tip (`Some(bit)`) or the base (`None`).
    fn seed(&mut self, id: &ObjectId, tip: Option<usize>) -> Result<()> {
        let i = self.ensure(id)?;
        let mut mask = vec![0u64; self.words];
        if let Some(bit) = tip {
            mask[bit / 64] |= 1 << (bit % 64);
        }
        self.paint(i, &mask, tip.is_none());
        Ok(())
    }

    fn run(&mut self) -> Result<()> {
        let mut mask = vec![0u64; self.words];
        while self.live > 0 {
            crate::cancel::check(self.cancel)?;
            let Some((_, Reverse(i))) = self.heap.pop() else {
                break;
            };
            let stale = self.stale(i);
            self.nodes[i as usize].done = true;
            mask.copy_from_slice(self.mask(i));
            let base = self.nodes[i as usize].base;
            // A stale commit adds nothing to a count, but its ancestors
            // still need its paint (they may be reachable from a tip too).
            if !stale {
                self.live -= 1;
                if !base {
                    for_each_bit(&mask, |bit| self.ahead[bit] += 1);
                } else if self.want_behind {
                    self.base_count += 1;
                    for_each_bit(&mask, |bit| self.both[bit] += 1);
                }
            }
            for pid in std::mem::take(&mut self.nodes[i as usize].parent_ids) {
                let j = self.ensure(&pid)?;
                self.paint(j, &mask, base);
            }
        }
        Ok(())
    }
}

/// Call `f` with the number of every bit set in `words`.
fn for_each_bit(words: &[u64], mut f: impl FnMut(usize)) {
    for (w, &word) in words.iter().enumerate() {
        let mut rest = word;
        while rest != 0 {
            f(w * 64 + rest.trailing_zeros() as usize);
            rest &= rest - 1;
        }
    }
}
