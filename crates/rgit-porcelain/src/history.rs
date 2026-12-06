// SPDX-License-Identifier: MIT
//! History beyond the plain walk (ADR 0005, step 6, #728).
//!
//! Path limiting ("History Simplification" in
//! `Documentation/rev-list-options.adoc`): whether two trees differ in the
//! paths of a pathspec, which decides whether a commit is TREESAME to a
//! parent. `rev-list`/`log` of the command line and
//! `rgit::Repository::log` both use it; the command line adds the
//! changed-path Bloom filters of the commit-graph and
//! `--simplify-by-decoration` on top.

use std::rc::Rc;

use rgit_hash::ObjectId;
use rgit_object::{Commit, ObjectKind, Tag, TreeIter};
use rgit_pathspec::{DirInterest, Pathspec};
use rgit_revwalk::revision::ObjectLookup;
use rgit_revwalk::walk::{CommitInfo, CommitSource};

/// The trees read last, so that a walk comparing each commit with its
/// parent reads the parent's trees only once (they are the next
/// commit's). Keep one per walk and pass it to [`TreeCache::differ`].
#[derive(Default)]
pub struct TreeCache {
    slots: Vec<(ObjectId, Rc<RawTree>)>,
    next: usize,
}

/// A tree as stored, with where its entries start.
struct RawTree {
    data: Vec<u8>,
    /// The offsets of the entries, then the length of `data`.
    starts: Vec<u32>,
}

impl RawTree {
    /// Splits `data` into entries (`None`: it does not split). The entries
    /// themselves are checked only when they are looked at.
    fn new(hash: rgit_hash::HashKind, data: Vec<u8>) -> Option<RawTree> {
        u32::try_from(data.len()).ok()?;
        let hash_len = hash.byte_len();
        let mut starts = Vec::with_capacity(data.len() / 32 + 2);
        let mut at = 0;
        while at < data.len() {
            starts.push(at as u32);
            let nul = memchr::memchr(0, &data[at..])?;
            at += nul + 1 + hash_len;
            if nul == 0 || at > data.len() {
                return None;
            }
        }
        starts.push(data.len() as u32);
        Some(RawTree { data, starts })
    }

    /// The number of entries.
    fn len(&self) -> usize {
        self.starts.len() - 1
    }

    /// The bytes of entry `i`.
    fn bytes(&self, i: usize) -> &[u8] {
        &self.data[self.starts[i] as usize..self.starts[i + 1] as usize]
    }

    /// Entry `i`; `None` if it is malformed.
    fn entry(&self, hash: rgit_hash::HashKind, i: usize) -> Option<Entry<'_>> {
        let e = TreeIter::new(hash, self.bytes(i)).next()?.ok()?;
        Some(Entry {
            name: e.name,
            mode: e.mode_bits,
            id: e.oid,
        })
    }

    /// The first entry that starts at or after byte `at`.
    fn entry_from(&self, at: usize) -> usize {
        self.starts[..self.len()].partition_point(|&s| (s as usize) < at)
    }
}

/// The length of the common prefix of `a` and `b`.
pub(crate) fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    const CHUNK: usize = 64;
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + CHUNK <= n && a[i..i + CHUNK] == b[i..i + CHUNK] {
        i += CHUNK;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

/// The length of the common suffix of `a` and `b`.
pub(crate) fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    const CHUNK: usize = 64;
    let n = a.len().min(b.len());
    let (la, lb) = (a.len(), b.len());
    let mut i = 0;
    while i + CHUNK <= n && a[la - i - CHUNK..la - i] == b[lb - i - CHUNK..lb - i] {
        i += CHUNK;
    }
    while i < n && a[la - i - 1] == b[lb - i - 1] {
        i += 1;
    }
    i
}

/// How many trees [`TreeCache`] keeps.
const CACHED_TREES: usize = 64;

impl TreeCache {
    pub fn new() -> TreeCache {
        TreeCache::default()
    }

    /// The raw contents of tree `tree` (empty for `None`).
    ///
    /// # Errors
    /// The id of a tree that cannot be read.
    fn raw<O: ObjectLookup + ?Sized>(
        &mut self,
        objects: &O,
        tree: Option<&ObjectId>,
    ) -> Result<Rc<RawTree>, ObjectId> {
        let hash = objects.hash_kind();
        let Some(tree) = tree else {
            return Ok(Rc::new(RawTree::new(hash, Vec::new()).expect("empty")));
        };
        if let Some((_, data)) = self.slots.iter().find(|(id, _)| id == tree) {
            return Ok(data.clone());
        }
        let data = match objects.read(tree).ok().flatten() {
            Some((ObjectKind::Tree, data)) => Rc::new(RawTree::new(hash, data).ok_or(*tree)?),
            _ => return Err(*tree),
        };
        if self.slots.len() < CACHED_TREES {
            self.slots.push((*tree, data.clone()));
        } else {
            self.slots[self.next] = (*tree, data.clone());
            self.next = (self.next + 1) % CACHED_TREES;
        }
        Ok(data)
    }

    /// [`trees_differ`] with the trees read through this cache.
    ///
    /// # Errors
    /// The id of a tree that cannot be read.
    pub fn differ<O: ObjectLookup + ?Sized>(
        &mut self,
        objects: &O,
        pathspec: &Pathspec,
        a: Option<&ObjectId>,
        b: Option<&ObjectId>,
        base: &mut Vec<u8>,
    ) -> Result<bool, ObjectId> {
        let (left, right) = (self.raw(objects, a)?, self.raw(objects, b)?);
        let len = base.len();
        let result = self.merge_walk(objects, pathspec, (&left, a), (&right, b), base);
        base.truncate(len);
        result
    }

    /// [`tree_has_match`] with the trees read through this cache.
    ///
    /// # Errors
    /// The id of a tree that cannot be read.
    pub fn has_match<O: ObjectLookup + ?Sized>(
        &mut self,
        objects: &O,
        pathspec: &Pathspec,
        tree: &ObjectId,
        base: &mut Vec<u8>,
    ) -> Result<bool, ObjectId> {
        let len = base.len();
        let data = self.raw(objects, Some(tree))?;
        for item in parse_entries(objects.hash_kind(), &data.data, Some(tree))? {
            base.truncate(len);
            base.extend_from_slice(item.name);
            let hit = if item.is_tree() {
                match pathspec.dir_interest(base) {
                    DirInterest::None => false,
                    DirInterest::All => true,
                    DirInterest::Maybe => {
                        base.push(b'/');
                        self.has_match(objects, pathspec, &item.id, base)?
                    }
                }
            } else {
                pathspec.matches(base)
            };
            if hit {
                base.truncate(len);
                return Ok(true);
            }
        }
        base.truncate(len);
        Ok(false)
    }

    /// [`trees_differ`] as a merge walk over both trees in their sorted
    /// order (`Documentation/gitformat-index.adoc`: "sorted ... as if the
    /// directory names had a trailing slash"). A file and a directory of
    /// the same name are not paired; that gives the same answer as pairing
    /// them (see [`TreeCache::check_pair`]). The entries both trees start
    /// and end with, byte for byte, are skipped without being parsed, and
    /// so are equal entries in between.
    fn merge_walk<O: ObjectLookup + ?Sized>(
        &mut self,
        objects: &O,
        pathspec: &Pathspec,
        (left, a): (&RawTree, Option<&ObjectId>),
        (right, b): (&RawTree, Option<&ObjectId>),
        base: &mut Vec<u8>,
    ) -> Result<bool, ObjectId> {
        let hash = objects.hash_kind();
        // Equal leading bytes are equal leading entries on both sides.
        let head = common_prefix(&left.data, &right.data);
        let first = left.entry_from(head + 1).saturating_sub(1);
        let (mut i, mut j) = (first, first);
        // Equal trailing bytes from an entry start that is one on both
        // sides too are equal trailing entries.
        let tail = common_suffix(&left.data[head..], &right.data[head..]);
        let (mut l_end, mut r_end) = (left.len(), right.len());
        let t = left.entry_from(left.data.len() - tail);
        if t < l_end {
            let at = left.starts[t] as usize + right.data.len() - left.data.len();
            let u = right.entry_from(at);
            if u < r_end && right.starts[u] as usize == at {
                (l_end, r_end) = (t, u);
            }
        }
        let bad = |side: Option<&ObjectId>| *side.expect("an empty tree has no entries");
        while i < l_end || j < r_end {
            if i < l_end && j < r_end && left.bytes(i) == right.bytes(j) {
                i += 1;
                j += 1;
                continue;
            }
            let l = match (i < l_end).then(|| left.entry(hash, i)) {
                Some(None) => return Err(bad(a)),
                l => l.flatten(),
            };
            let r = match (j < r_end).then(|| right.entry(hash, j)) {
                Some(None) => return Err(bad(b)),
                r => r.flatten(),
            };
            let (x, y) = match (l, r) {
                (Some(l), Some(r)) => match tree_order(&l, &r) {
                    std::cmp::Ordering::Less => (Some(l), None),
                    std::cmp::Ordering::Greater => (None, Some(r)),
                    std::cmp::Ordering::Equal => (Some(l), Some(r)),
                },
                (l, r) => (l, if l.is_some() { None } else { r }),
            };
            i += usize::from(x.is_some());
            j += usize::from(y.is_some());
            if self.check_pair(objects, pathspec, x.as_ref(), y.as_ref(), base)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether entries `x` and `y` of the same name (one may be missing)
    /// differ in a path of `pathspec`. `base` is the directory of both; it
    /// is left extended. A file paired with a directory gives the same
    /// answer as each of them checked alone (the file against nothing, the
    /// directory against nothing), which the merge walk relies on.
    fn check_pair<O: ObjectLookup + ?Sized>(
        &mut self,
        objects: &O,
        pathspec: &Pathspec,
        x: Option<&Entry<'_>>,
        y: Option<&Entry<'_>>,
        base: &mut Vec<u8>,
    ) -> Result<bool, ObjectId> {
        let len = base.len();
        let name = x.or(y).expect("one side").name;
        if let (Some(x), Some(y)) = (x, y)
            && x.mode == y.mode
            && x.id == y.id
        {
            return Ok(false);
        }
        base.truncate(len);
        base.extend_from_slice(name);
        let x_tree = x.filter(|i| i.is_tree());
        let y_tree = y.filter(|i| i.is_tree());
        if (x_tree.is_some() || y_tree.is_some())
            && pathspec.dir_interest(base) == DirInterest::None
        {
            // Only files of the same name can matter.
            let file = x.filter(|i| !i.is_tree()).or(y.filter(|i| !i.is_tree()));
            let hit = file.is_some() && pathspec.matches(base);
            base.truncate(len);
            return Ok(hit);
        }
        if let (Some(xt), Some(yt)) = (x_tree, y_tree) {
            base.push(b'/');
            let hit = self.differ(objects, pathspec, Some(&xt.id), Some(&yt.id), base);
            base.truncate(len);
            return hit;
        }
        for side in [x, y].into_iter().flatten() {
            base.truncate(len + name.len());
            let hit = if side.is_tree() {
                base.push(b'/');
                self.has_match(objects, pathspec, &side.id, base)?
            } else {
                pathspec.matches(base)
            };
            if hit {
                base.truncate(len);
                return Ok(true);
            }
        }
        base.truncate(len);
        Ok(false)
    }
}

/// The parsed entries of the raw tree `data` (of `id`).
fn parse_entries<'d>(
    hash: rgit_hash::HashKind,
    data: &'d [u8],
    id: Option<&ObjectId>,
) -> Result<Vec<Entry<'d>>, ObjectId> {
    let mut out = Vec::new();
    for entry in TreeIter::new(hash, data) {
        let entry = entry.map_err(|_| *id.expect("empty trees parse"))?;
        out.push(Entry {
            name: entry.name,
            mode: entry.mode_bits,
            id: entry.oid,
        });
    }
    Ok(out)
}

/// One tree entry, borrowed from the raw tree.
#[derive(Clone, Copy)]
struct Entry<'d> {
    name: &'d [u8],
    mode: u32,
    id: ObjectId,
}

impl Entry<'_> {
    fn is_tree(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }
}

/// The order of tree entries (`Documentation/gitformat-index.adoc`
/// "sorted ... as if the directory names had a trailing slash"): names
/// compared bytewise, a tree's name followed by `/`.
fn tree_order(a: &Entry<'_>, b: &Entry<'_>) -> std::cmp::Ordering {
    let n = a.name.len().min(b.name.len());
    match a.name[..n].cmp(&b.name[..n]) {
        std::cmp::Ordering::Equal => {}
        o => return o,
    }
    let next = |e: &Entry<'_>| match e.name.get(n) {
        Some(&c) => c,
        None if e.is_tree() => b'/',
        None => 0,
    };
    next(a).cmp(&next(b))
}

/// Whether some path of `pathspec` differs between the trees `a` and `b`
/// (`None`: the empty tree), below the directory `base`, which ends in
/// `/` unless empty. `base` is restored before returning.
///
/// Both trees are walked in step in their sorted order; subtrees with the
/// same id on both sides and directories outside the pathspec are not
/// read. A walk over many commits should keep a [`TreeCache`] instead.
///
/// # Errors
/// The id of a tree that cannot be read.
pub fn trees_differ<O: ObjectLookup + ?Sized>(
    objects: &O,
    pathspec: &Pathspec,
    a: Option<&ObjectId>,
    b: Option<&ObjectId>,
    base: &mut Vec<u8>,
) -> Result<bool, ObjectId> {
    TreeCache::new().differ(objects, pathspec, a, b, base)
}

/// Whether the tree `tree` (at `base`, ending in `/` unless empty) holds
/// a path of `pathspec`. `base` is restored before returning.
///
/// # Errors
/// The id of a tree that cannot be read.
pub fn tree_has_match<O: ObjectLookup + ?Sized>(
    objects: &O,
    pathspec: &Pathspec,
    tree: &ObjectId,
    base: &mut Vec<u8>,
) -> Result<bool, ObjectId> {
    TreeCache::new().has_match(objects, pathspec, tree, base)
}

/// Commits read through an [`ObjectLookup`] for the walks of `describe`
/// and `name-rev`: parents adjusted for the shallow boundary and grafts,
/// committer time. The error is the id of a commit that cannot be read.
pub struct Commits<'a> {
    /// Where the commits are read.
    pub objects: &'a dyn ObjectLookup,
}

impl CommitSource for Commits<'_> {
    type Error = ObjectId;
    fn load(&mut self, id: &ObjectId) -> Result<CommitInfo, ObjectId> {
        let (kind, data) = self.objects.read(id).ok().flatten().ok_or(*id)?;
        if kind != ObjectKind::Commit {
            return Err(*id);
        }
        let commit = Commit::parse(self.objects.hash_kind(), &data).map_err(|_| *id)?;
        let parents = if self.objects.is_shallow(id) {
            Vec::new()
        } else if let Some(grafted) = self.objects.grafted_parents(id) {
            grafted
        } else {
            commit.parents().map_err(|_| *id)?
        };
        let time = commit
            .committer()
            .and_then(|c| c.time())
            .map_or(0, |t| t.seconds);
        Ok(CommitInfo { parents, time })
    }
}

/// Follow tags to the first object that is not a tag (`None` if one on
/// the way is missing).
#[must_use]
pub fn peel(objects: &dyn ObjectLookup, id: &ObjectId) -> Option<ObjectId> {
    let mut cur = *id;
    for _ in 0..64 {
        let (kind, data) = objects.read(&cur).ok().flatten()?;
        if kind != ObjectKind::Tag {
            return Some(cur);
        }
        cur = Tag::parse(objects.hash_kind(), &data).ok()?.object().ok()?;
    }
    None
}

/// `merge-base --fork-point <ref> <head>` (`git rebase --fork-point`):
/// the newest entry of the ref's reflog (`reflog`, the raw file; or its
/// value `current`) that is an ancestor of `head`. The old value of an
/// entry counts too, so a ref whose reflog starts with an update (not its
/// creation) still knows where it was before. `is_commit` says whether
/// an id names a commit, `is_ancestor(a, b)` whether `a` is an ancestor
/// of (or equal to) `b`.
///
/// ```
/// use rgit_hash::{HashKind, ObjectId};
/// let id = ObjectId::from_hex(HashKind::Sha1, b"1111111111111111111111111111111111111111").unwrap();
/// let found = rgit_porcelain::history::fork_point::<()>(
///     Some(id),
///     b"",
///     HashKind::Sha1,
///     &id,
///     |_| true,
///     |a, b| Ok(a == b),
/// );
/// assert_eq!(found, Ok(Some(id)));
/// ```
///
/// # Errors
/// The errors of `is_ancestor`.
pub fn fork_point<E>(
    current: Option<ObjectId>,
    reflog: &[u8],
    hash: rgit_hash::HashKind,
    head: &ObjectId,
    mut is_commit: impl FnMut(&ObjectId) -> bool,
    mut is_ancestor: impl FnMut(&ObjectId, &ObjectId) -> Result<bool, E>,
) -> Result<Option<ObjectId>, E> {
    let mut candidates: Vec<ObjectId> = current.into_iter().collect();
    let mut entries: Vec<ObjectId> = Vec::new();
    for line in reflog.split(|&b| b == b'\n') {
        let mut fields = line.split(|&b| b == b' ');
        for field in [fields.next(), fields.next()].into_iter().flatten() {
            if let Ok(id) = ObjectId::from_hex(hash, field)
                && !id.is_null()
            {
                entries.push(id);
            }
        }
    }
    candidates.extend(entries.into_iter().rev());
    // The candidate closest to `head` among those it contains.
    let mut seen = std::collections::HashSet::new();
    let mut best: Option<ObjectId> = None;
    for c in candidates {
        if !seen.insert(c) {
            continue;
        }
        if !is_commit(&c) || !is_ancestor(&c, head)? {
            continue;
        }
        match best {
            Some(b) if !is_ancestor(&b, &c)? => {}
            _ => best = Some(c),
        }
    }
    Ok(best)
}
