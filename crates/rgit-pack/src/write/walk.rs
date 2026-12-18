// SPDX-License-Identifier: MIT

//! Which objects go into a pack, and in which order.
//!
//! [`enumerate`] lists the objects reachable from some tips and not from
//! others, like `git rev-list --objects <tips> --not <haves>`
//! (`Documentation/git-rev-list.adoc`). It is a small stand-alone walk
//! until the revision walker (#78) exists; it reads everything through an
//! [`ObjectSource`].
//!
//! [`pack_order`] arranges a list of objects the way packs are usually laid
//! out: commits newest first, each annotated tag right after the commit it
//! points to, then trees, then blobs, each group in walk order. Readers of
//! the pack then find the objects of recent history close together.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};

type IdSet = rgit_hash::OidSet;

use rgit_hash::{HashKind, ObjectId, OidMap};
use rgit_object::{Commit, Tag, TreeIter};

use super::filter::Compiled;
use super::{
    FilterError, FilterState, ObjectFilter, ObjectSource, SparsePatterns, Verdict, WriteError,
};
use crate::ObjectKind;

/// One tip of a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tip {
    /// The object (any type; tags are peeled).
    pub id: ObjectId,
    /// `true` for `^<rev>` / after `--not`: objects reachable from it are
    /// left out.
    pub exclude: bool,
}

/// The part of the write order an object is in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Phase {
    /// The list order up to the first tagged object (or all of it), the
    /// tagged objects and the tags: a delta is written after its base,
    /// even when the base comes later.
    #[default]
    Lead,
    /// The other commits and the trees: in list order, but the deltas
    /// taken from a pack wait for the last phase.
    Middle,
    /// The rest: family by family (a base with the deltas against it),
    /// going through the list in order, the trees and the waiting deltas
    /// among them.
    Rest,
}

/// An object to pack, with what the order needs to know about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListedObject {
    /// The object.
    pub id: ObjectId,
    /// Its type.
    pub kind: ObjectKind,
    /// [`name_hash`] of the path the object was found under (0: none).
    /// Objects with equal or similar names are compared in the delta
    /// search.
    pub name_hash: u32,
    /// The `delta` attribute of the path is unset: the object takes no part
    /// in the delta search.
    pub no_delta: bool,
    /// Where [`pack_order_tagged`] put the object (see [`Phase`]).
    pub phase: Phase,
}

// Lists hold one per object: keep it at an id, a type and a hash.
const _: () = assert!(std::mem::size_of::<ListedObject>() <= 40);

impl ListedObject {
    /// An object without a path.
    pub fn new(id: ObjectId, kind: ObjectKind) -> ListedObject {
        ListedObject {
            id,
            kind,
            name_hash: 0,
            no_delta: false,
            phase: Phase::Lead,
        }
    }
}

/// The sort key of a path for the delta search: git's name hash of the
/// whole path (whitespace skipped; the empty path gives 0). Paths that end
/// alike get close keys, so that versions of a file, and files of one
/// kind, meet in the delta window.
pub fn name_hash(path: &[u8]) -> u32 {
    crate::bitmap::name_hash_v1(path)
}

/// Steps the commit walk goes on once only excluded commits are queued.
const SLOP: u32 = 5;

/// A commit waiting in the walk queue, ordered by committer time (newest
/// first), then by insertion order.
struct Queued {
    time: i64,
    seq: u64,
    id: ObjectId,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Queued {}
impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Queued {
    fn cmp(&self, other: &Self) -> Ordering {
        self.time
            .cmp(&other.time)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

struct ParsedCommit {
    tree: ObjectId,
    parents: Vec<ObjectId>,
    time: i64,
}

struct Walker<'a, S: ObjectSource + ?Sized> {
    source: &'a S,
    hash: HashKind,
    commits: HashMap<ObjectId, ParsedCommit>,
    /// Tips listed without a path (position in the output): the first
    /// path a commit's tree has them under names them.
    unnamed: std::cell::RefCell<HashMap<ObjectId, usize>>,
    /// The tree walked last under each path (see [`Prev`]).
    last: std::cell::RefCell<HashMap<Vec<u8>, Vec<u8>>>,
    last_bytes: std::cell::Cell<usize>,
    ticks: std::cell::Cell<u32>,
    release: Option<fn()>,
    cancel: Option<&'a rgit_progress::callback::Cancel>,
}

impl<S: ObjectSource + ?Sized> Walker<'_, S> {
    fn read(&self, id: &ObjectId) -> Result<crate::Object, WriteError> {
        if self.cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(WriteError::Cancelled);
        }
        match self.source.read(id) {
            Ok(Some(o)) => Ok(o),
            Ok(None) => Err(WriteError::Missing(*id)),
            Err(e) => Err(WriteError::read(*id, e)),
        }
    }

    fn read_kind(&self, id: &ObjectId, expected: ObjectKind) -> Result<Vec<u8>, WriteError> {
        let o = match self.read(id) {
            // git: `bad tree object <id>` for a tree that is not there.
            Err(WriteError::Missing(_)) if expected == ObjectKind::Tree => {
                return Err(WriteError::Corrupt {
                    id: *id,
                    kind: ObjectKind::Tree,
                });
            }
            other => other?,
        };
        if o.kind != expected {
            return Err(WriteError::WrongType {
                id: *id,
                found: o.kind,
                expected,
            });
        }
        Ok(o.data)
    }

    fn commit(&mut self, id: &ObjectId) -> Result<&ParsedCommit, WriteError> {
        if !self.commits.contains_key(id) {
            let data = self.read_kind(id, ObjectKind::Commit)?;
            let corrupt = || WriteError::Corrupt {
                id: *id,
                kind: ObjectKind::Commit,
            };
            let c = Commit::parse(self.hash, &data).map_err(|_| corrupt())?;
            let time = c
                .committer()
                .and_then(|s| s.time())
                .map_or(0, |t| t.seconds);
            let parsed = ParsedCommit {
                tree: c.tree().map_err(|_| corrupt())?,
                // A shallow commit has no parents here.
                parents: if self.source.is_shallow(id) {
                    Vec::new()
                } else {
                    c.parents().map_err(|_| corrupt())?
                },
                time,
            };
            self.commits.insert(*id, parsed);
        }
        Ok(&self.commits[id])
    }

    /// Peel tags. Returns the tags passed on the way and the final object.
    fn peel(&self, id: ObjectId) -> Result<(Vec<ListedObject>, ObjectId, ObjectKind), WriteError> {
        let mut tags = Vec::new();
        let mut cur = id;
        loop {
            // The final object is not read: it may be a large blob.
            if let Ok(Some((kind, _))) = self.source.header(&cur) {
                if kind != ObjectKind::Tag {
                    return Ok((tags, cur, kind));
                }
            }
            let o = self.read(&cur)?;
            if o.kind != ObjectKind::Tag {
                return Ok((tags, cur, o.kind));
            }
            let target = Tag::parse(self.hash, &o.data)
                .and_then(|t| t.object())
                .map_err(|_| WriteError::Corrupt {
                    id: cur,
                    kind: ObjectKind::Tag,
                })?;
            tags.push(ListedObject::new(cur, ObjectKind::Tag));
            if tags.len() > 10_000 {
                return Err(WriteError::Corrupt {
                    id: cur,
                    kind: ObjectKind::Tag,
                });
            }
            cur = target;
        }
    }

    /// The sparse walk of the excluded side: starting with the root trees,
    /// add the entries of the `excluded` trees to `seen` (and `edges`),
    /// and descend only into names where an `included` tree has a tree
    /// not seen yet and an excluded tree has a tree too.
    fn mark_sparse(
        &self,
        included: Vec<ObjectId>,
        excluded: Vec<ObjectId>,
        seen: &mut IdSet,
        mut edges: Option<&mut Vec<ListedObject>>,
    ) -> Result<(), WriteError> {
        // The hashes of the paths are only needed for the edge objects.
        let want_hash = edges.is_some();
        let mut mark = |seen: &mut IdSet, id: ObjectId, kind, path: Option<(u32, &[u8])>| {
            if seen.insert(id) {
                if let Some(e) = edges.as_deref_mut() {
                    let hash = path.map_or(0, |(p, n)| crate::bitmap::name_hash_v1_continue(p, n));
                    e.push(ListedObject {
                        name_hash: hash,
                        ..ListedObject::new(id, kind)
                    });
                }
            }
        };
        for t in &excluded {
            mark(seen, *t, ObjectKind::Tree, None);
        }
        // Per group: the hash of the path the trees are found under, with
        // its slash (0 at the root).
        let mut groups = vec![(included, excluded, 0u32)];
        while let Some((inc, exc, prefix)) = groups.pop() {
            self.tick();
            type Sides = (Vec<ObjectId>, Vec<ObjectId>);
            let mut by_name: BTreeMap<Vec<u8>, Sides> = BTreeMap::new();
            let mut done: IdSet = IdSet::default();
            for t in exc.iter().filter(|t| done.insert(**t)) {
                // What the other side has need not be complete here.
                let Ok(data) = self.read_kind(t, ObjectKind::Tree) else {
                    continue;
                };
                for entry in TreeIter::new(self.hash, &data) {
                    // A damaged tree of the other side counts as far as it reads.
                    let Ok(entry) = entry else {
                        break;
                    };
                    let is_tree = match entry.mode_bits & 0o170000 {
                        0o160000 => continue,
                        0o040000 => true,
                        _ => false,
                    };
                    let kind = if is_tree {
                        ObjectKind::Tree
                    } else {
                        ObjectKind::Blob
                    };
                    mark(
                        seen,
                        entry.oid,
                        kind,
                        want_hash.then_some((prefix, entry.name)),
                    );
                    if is_tree {
                        match by_name.get_mut(entry.name) {
                            Some(sides) => sides.1.push(entry.oid),
                            None => {
                                by_name.insert(entry.name.to_vec(), (Vec::new(), vec![entry.oid]));
                            }
                        }
                    }
                }
            }
            let mut done: IdSet = IdSet::default();
            // The tree before: an entry it has too was looked at then.
            let mut prev = Prev::new(Vec::new());
            for t in inc
                .iter()
                .filter(|t| !seen.contains(*t) && done.insert(**t))
            {
                let data = self.read_kind(t, ObjectKind::Tree)?;
                let mut pos = 0;
                while pos < data.len() {
                    let skipped = prev.skip_run(self.hash, &data[pos..]);
                    if skipped > 0 {
                        pos += skipped;
                        continue;
                    }
                    let Some(entry) = TreeIter::new(self.hash, &data[pos..]).next() else {
                        break;
                    };
                    let entry = entry.map_err(|_| WriteError::Corrupt {
                        id: *t,
                        kind: ObjectKind::Tree,
                    })?;
                    let len = entry.mode_digits.len() + entry.name.len() + 2 + self.hash.byte_len();
                    let known = prev.same(self.hash, &data[pos..pos + len], &entry);
                    pos += len;
                    if entry.mode_bits & 0o170000 == 0o040000
                        && !known
                        && !seen.contains(&entry.oid)
                    {
                        if let Some(sides) = by_name.get_mut(entry.name) {
                            sides.0.push(entry.oid);
                        }
                    }
                }
                prev = Prev::new(data);
            }
            for (name, (inc, exc)) in by_name {
                if !inc.is_empty() && !exc.is_empty() {
                    let hash = crate::bitmap::name_hash_v1_continue(prefix, &name);
                    groups.push((inc, exc, crate::bitmap::name_hash_v1_continue(hash, b"/")));
                }
            }
        }
        Ok(())
    }

    /// Add `root` and everything below it to `seen`, appending the objects
    /// not seen before to `out` (pre-order, entries in tree order).
    /// Submodule commits (gitlinks) are not followed.
    fn walk_tree(
        &self,
        root: ObjectId,
        seen: &mut IdSet,
        out: Option<&mut Vec<ListedObject>>,
    ) -> Result<(), WriteError> {
        self.walk_named_tree(root, b"", seen, out)
    }

    /// A listed tip without a path met in a tree: it takes the path hash
    /// of the first place a tree has it.
    fn name_late(
        &self,
        id: &ObjectId,
        prefix: u32,
        name: &[u8],
        out: &mut Option<&mut Vec<ListedObject>>,
    ) {
        if let Some(i) = self.unnamed.borrow_mut().remove(id) {
            if let Some(o) = out.as_deref_mut() {
                o[i].name_hash = crate::bitmap::name_hash_v1_continue(prefix, name);
            }
        }
    }

    /// [`Walker::walk_tree`] for a tree found under `name` (the path of a
    /// tree named as a tip; empty for the root tree of a commit).
    fn walk_named_tree(
        &self,
        root: ObjectId,
        name: &[u8],
        seen: &mut IdSet,
        mut out: Option<&mut Vec<ListedObject>>,
    ) -> Result<(), WriteError> {
        self.tick();
        if !seen.insert(root) {
            return Ok(());
        }
        let push = |out: &mut Option<&mut Vec<ListedObject>>, id, kind, hash: u32| {
            if let Some(o) = out.as_deref_mut() {
                o.push(ListedObject {
                    name_hash: hash,
                    ..ListedObject::new(id, kind)
                });
            }
        };
        let root_hash = name_hash(name);
        push(&mut out, root, ObjectKind::Tree, root_hash);
        // Depth-first with an explicit stack of frames. The hash of the
        // path of each tree on the stack comes with its slash.
        let mut path: Vec<u8> = Vec::new();
        let first = self.read_kind(&root, ObjectKind::Tree)?;
        let mut stack: Vec<Frame> = vec![Frame {
            id: root,
            data: first,
            pos: 0,
            prefix: if name.is_empty() {
                0
            } else {
                crate::bitmap::name_hash_v1_continue(root_hash, b"/")
            },
            prev: Prev::new(self.take_last(&path)),
            path_len: 0,
        }];
        while let Some(f) = stack.last_mut() {
            if f.pos >= f.data.len() {
                let f = stack.pop().expect("a frame");
                path.truncate(f.path_len);
                self.keep_last(&path, f.data);
                path.truncate(stack.last().map_or(0, |p| p.path_len));
                continue;
            }
            // Entries the earlier version of this tree has too were looked
            // at then.
            let skipped = f.prev.skip_run(self.hash, &f.data[f.pos..]);
            if skipped > 0 {
                f.pos += skipped;
                continue;
            }
            let entry = match TreeIter::new(self.hash, &f.data[f.pos..]).next() {
                None => {
                    f.pos = f.data.len();
                    continue;
                }
                Some(Err(_)) => {
                    return Err(WriteError::Corrupt {
                        id: f.id,
                        kind: ObjectKind::Tree,
                    });
                }
                Some(Ok(e)) => e,
            };
            let len = entry.mode_digits.len() + entry.name.len() + 2 + self.hash.byte_len();
            let known = f.prev.same(self.hash, &f.data[f.pos..f.pos + len], &entry);
            f.pos += len;
            if known {
                continue;
            }
            let id = entry.oid;
            match entry.mode_bits & 0o170000 {
                0o160000 => {}
                0o040000 => {
                    if !seen.insert(id) {
                        self.name_late(&id, f.prefix, entry.name, &mut out);
                    } else {
                        // The hash of the path is needed for the objects
                        // not seen before only.
                        let (hash, below) = if out.is_some() {
                            let h = crate::bitmap::name_hash_v1_continue(f.prefix, entry.name);
                            (h, crate::bitmap::name_hash_v1_continue(h, b"/"))
                        } else {
                            (0, 0)
                        };
                        push(&mut out, id, ObjectKind::Tree, hash);
                        path.truncate(f.path_len);
                        path.extend_from_slice(entry.name);
                        path.push(b'/');
                        let path_len = path.len();
                        let sub = self.read_kind(&id, ObjectKind::Tree)?;
                        let prev = Prev::new(self.take_last(&path));
                        stack.push(Frame {
                            id,
                            data: sub,
                            pos: 0,
                            prefix: below,
                            prev,
                            path_len,
                        });
                    }
                }
                _ => {
                    if seen.insert(id) {
                        if out.is_some() {
                            let hash = crate::bitmap::name_hash_v1_continue(f.prefix, entry.name);
                            push(&mut out, id, ObjectKind::Blob, hash);
                        }
                    } else {
                        self.name_late(&id, f.prefix, entry.name, &mut out);
                    }
                }
            }
        }
        Ok(())
    }

    /// Now and then, while walking, let the caller give memory back.
    fn tick(&self) {
        let n = self.ticks.get().wrapping_add(1);
        self.ticks.set(n);
        if n % 256 == 0
            && let Some(release) = self.release
        {
            release();
        }
    }

    /// The tree last walked under `path`, to compare the next one with.
    fn take_last(&self, path: &[u8]) -> Vec<u8> {
        match self.last.borrow_mut().remove(path) {
            Some(data) => {
                self.last_bytes.set(self.last_bytes.get() - data.len());
                data
            }
            None => Vec::new(),
        }
    }

    /// Remember a walked tree as the one to compare the next under `path` with.
    fn keep_last(&self, path: &[u8], data: Vec<u8>) {
        if self.last_bytes.get() + data.len() <= LAST_LIMIT {
            self.last_bytes.set(self.last_bytes.get() + data.len());
            if let Some(old) = self.last.borrow_mut().insert(path.to_vec(), data) {
                self.last_bytes.set(self.last_bytes.get() - old.len());
            }
        }
    }
}

/// How much of the trees walked last the walk keeps (see [`Prev`]).
const LAST_LIMIT: usize = 64 << 20;

/// A tree on the stack of the tree walk.
struct Frame {
    id: ObjectId,
    data: Vec<u8>,
    pos: usize,
    prefix: u32,
    prev: Prev,
    /// The length of the path (with its slash) of the tree in the path buffer.
    path_len: usize,
}

/// An earlier version of a tree whose entries have all been looked at:
/// an entry that is the same in both needs no second look. Entries of
/// both trees come in tree order, so a single pass over both finds them;
/// where the order is not kept nothing is skipped, which is no mistake.
struct Prev {
    data: Vec<u8>,
    pos: usize,
}

impl Prev {
    fn new(data: Vec<u8>) -> Prev {
        Prev { data, pos: 0 }
    }

    /// Skip the whole entries at the start of `cur` that the earlier
    /// version has at its position too: the number of bytes skipped.
    fn skip_run(&mut self, hash: HashKind, cur: &[u8]) -> usize {
        let prev = &self.data[self.pos..];
        let max = cur.len().min(prev.len());
        let mut n = 0;
        while n + 64 <= max && cur[n..n + 64] == prev[n..n + 64] {
            n += 64;
        }
        while n < max && cur[n] == prev[n] {
            n += 1;
        }
        let mut iter = TreeIter::new(hash, &cur[..n]);
        let mut done = 0;
        loop {
            let before = iter.rest().len();
            match iter.skip_entry() {
                Some(Ok(())) => done += before - iter.rest().len(),
                _ => break,
            }
        }
        self.pos += done;
        done
    }

    /// Whether the earlier version holds `raw`, the bytes of `entry`.
    fn same(&mut self, hash: HashKind, raw: &[u8], entry: &rgit_object::TreeEntryRef<'_>) -> bool {
        while self.pos < self.data.len() {
            let rest = &self.data[self.pos..];
            let Some(Ok(p)) = TreeIter::new(hash, rest).next() else {
                self.pos = self.data.len();
                return false;
            };
            let len = p.mode_digits.len() + p.name.len() + 2 + hash.byte_len();
            if &rest[..len] == raw {
                self.pos += len;
                return true;
            }
            if rgit_object::entry_cmp(p.name, p.is_tree(), entry.name, entry.is_tree())
                == Ordering::Less
            {
                self.pos += len;
            } else {
                return false;
            }
        }
        false
    }
}

/// List the objects reachable from the tips with `exclude == false` and
/// not reachable from those with `exclude == true`, in `rev-list
/// --objects` order: commits newest first, then the tags, trees and blobs
/// named as tips, then the trees and blobs of each commit.
///
/// Like `git rev-list`, trees and blobs are left out when they are
/// reachable from the tree of an excluded parent of a listed commit (and
/// from excluded trees and blobs named as tips); objects that the
/// excluded side has only elsewhere in its history are still listed. The
/// result was checked against `git rev-list --objects` for random
/// (wants, haves) pairs in git's own history.
pub fn enumerate<S: ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    tips: &[Tip],
) -> Result<Vec<ListedObject>, WriteError> {
    walk_objects(source, hash, tips, false, false, None)
}

/// Like [`enumerate`], and also returns the trees and blobs of the edge:
/// the excluded parents of listed commits, and excluded trees named as
/// tips. The other side has them, so they can serve as delta bases of a
/// thin pack ([`write_thin_pack`](super::write_thin_pack)).
///
/// With `sparse` (`pack-objects --sparse`, `pack.useSparse`) the trees of
/// excluded parents are only walked along the paths where the listed
/// commits have trees that differ from them: an object that the other
/// side has only under another path is listed again (a copied directory,
/// for example), but the walk stays small for a small change in a big
/// tree. Only the objects seen on those paths are returned as edge.
pub fn enumerate_with_edges<S: ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    tips: &[Tip],
    sparse: bool,
) -> Result<(Vec<ListedObject>, Vec<ListedObject>), WriteError> {
    let mut edges = Vec::new();
    let listed = walk_objects(source, hash, tips, sparse, false, Some(&mut edges))?;
    Ok((listed, edges))
}

/// Like [`enumerate_with_edges`] without `sparse`, but the edge also holds
/// the trees of the excluded tips, not only those of the excluded parents
/// of listed commits (`rev-list
/// --objects-edge-aggressive`, used for thin packs from shallow
/// repositories, where the parents are often cut off). Trees and blobs the
/// edge holds are not listed.
pub fn enumerate_with_edges_aggressive<S: ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    tips: &[Tip],
) -> Result<(Vec<ListedObject>, Vec<ListedObject>), WriteError> {
    let mut edges = Vec::new();
    let listed = walk_objects(source, hash, tips, false, true, Some(&mut edges))?;
    Ok((listed, edges))
}

/// How [`enumerate_with`] walks.
#[derive(Clone, Copy, Default)]
pub struct EnumerateOptions<'a> {
    /// See [`enumerate_with_edges`].
    pub sparse: bool,
    /// See [`enumerate_with_edges_aggressive`].
    pub aggressive: bool,
    /// Leave out the objects this filter does not accept (`--filter`).
    /// The tips themselves are always listed. The edge is the same as
    /// without a filter, as in git: the trees and blobs of the excluded
    /// commits stay delta bases for the objects the filter lets through.
    pub filter: Option<&'a ObjectFilter>,
    /// Tips that nobody named: they come from a set of references
    /// (`--all`, `--reflog`, ...). The filter applies to the trees and
    /// blobs among them and behind their tags, as it does not to the
    /// tips given one by one.
    pub unnamed_tips: &'a [ObjectId],
    /// The patterns of the `sparse:oid=` filters of `filter`, in order
    /// ([`ObjectFilter::sparse_specs`]); a filter with such a filter is
    /// refused without them.
    pub sparse_patterns: &'a [&'a dyn SparsePatterns],
    /// The names trees were named by as tips (`<rev>:<path>`): the paths
    /// in them that the sparse patterns see start with it.
    pub tip_names: Option<&'a HashMap<ObjectId, Vec<u8>>>,
    /// Objects to leave out (`--exclude-promisor-objects[-best-effort]`).
    pub leave_out: LeaveOut<'a>,
    /// Called now and then during the walk, to let the caller give memory
    /// back (the allocator's free pages, say).
    pub release: Option<fn()>,
    /// Checked before each object is read: the walk then ends with
    /// [`WriteError::Cancelled`].
    pub cancel: Option<&'a rgit_progress::callback::Cancel>,
}

/// Objects [`enumerate_with`] leaves out.
#[derive(Debug, Clone, Copy, Default)]
pub enum LeaveOut<'a> {
    /// Nothing.
    #[default]
    Nothing,
    /// These objects: they are neither listed nor walked past
    /// (`--exclude-promisor-objects`, with the promisor objects).
    Objects(&'a HashSet<ObjectId>),
    /// The trees and blobs among these objects, which are not walked past
    /// either; a commit among them is listed, but neither its tree nor its
    /// parents are walked (`--exclude-promisor-objects-best-effort`, with
    /// the objects in promisor packs, as observed).
    BestEffort(&'a HashSet<ObjectId>),
}

impl std::fmt::Debug for EnumerateOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnumerateOptions")
            .field("sparse", &self.sparse)
            .field("aggressive", &self.aggressive)
            .field("filter", &self.filter)
            .field("unnamed_tips", &self.unnamed_tips.len())
            .field("sparse_patterns", &self.sparse_patterns.len())
            .finish_non_exhaustive()
    }
}

/// [`enumerate_with_edges`] with all options: the listed objects and the
/// edge.
pub fn enumerate_with<S: ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    tips: &[Tip],
    opts: &EnumerateOptions<'_>,
) -> Result<(Vec<ListedObject>, Vec<ListedObject>), WriteError> {
    let filter = match opts.filter {
        Some(f) => {
            let c = f.compile().map_err(WriteError::Filter)?;
            if c.sparse != opts.sparse_patterns.len() || c.sparse > 64 {
                return Err(WriteError::Filter(FilterError::Unsupported(f.to_spec())));
            }
            Some(c)
        }
        None => None,
    };
    let no_names = HashMap::new();
    let names = Filtered {
        tip_names: opts.tip_names.unwrap_or(&no_names),
    };
    let mut state = match opts.filter {
        Some(f) => {
            let mut next = 0;
            let mut load = |_: &str| -> Result<Box<dyn SparsePatterns + '_>, FilterError> {
                let p = opts.sparse_patterns[next];
                next += 1;
                Ok(Box::new(BorrowedPatterns(p)))
            };
            Some(FilterState::new(f, false, &mut load).map_err(WriteError::Filter)?)
        }
        None => None,
    };
    let mut edges = Vec::new();
    let listed = walk_objects_filtered(
        source,
        hash,
        tips,
        opts.sparse,
        opts.aggressive,
        Some(&mut edges),
        filter
            .as_ref()
            .zip(state.as_mut())
            .map(|(c, s)| (c, s, &names)),
        opts.unnamed_tips,
        opts.leave_out,
        opts.tip_names,
        opts.release,
        opts.cancel,
    )?;
    Ok((listed, edges))
}

fn walk_objects<S: ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    tips: &[Tip],
    sparse: bool,
    aggressive: bool,
    edge_objects: Option<&mut Vec<ListedObject>>,
) -> Result<Vec<ListedObject>, WriteError> {
    walk_objects_filtered(
        source,
        hash,
        tips,
        sparse,
        aggressive,
        edge_objects,
        None,
        &[],
        LeaveOut::Nothing,
        None,
        None,
        None,
    )
}

/// What a filtered walk knows besides the filter.
struct Filtered<'a> {
    /// See [`EnumerateOptions::tip_names`].
    tip_names: &'a HashMap<ObjectId, Vec<u8>>,
}

/// What the filtered tree walk has done so far.
#[derive(Default)]
struct WalkState {
    /// Objects in the output.
    listed: IdSet,
    /// Objects the filter has seen and does not want to see again (listed
    /// or left out). A blob named as a tip after a tree that holds it is
    /// not listed either (as `rev-list` behaves).
    seen: IdSet,
    /// Trees the filter wants to see again.
    revisit: IdSet,
}

/// A borrowed set of sparse patterns as the filter keeps them.
struct BorrowedPatterns<'a>(&'a dyn SparsePatterns);

impl SparsePatterns for BorrowedPatterns<'_> {
    fn decide(&self, path: &[u8], is_dir: bool) -> Option<bool> {
        self.0.decide(path, is_dir)
    }
}

impl<S: ObjectSource + ?Sized> Walker<'_, S> {
    /// List `root` and what is below it as far as the filter accepts it
    /// (the object filter walk of `rev-list --objects`, see
    /// [`FilterState`]). `reader` holds what the reader has and is not
    /// changed.
    ///
    /// A `provided` root (a tree named as a tip) is listed whatever the
    /// filter says, and for `tree:<depth>` its entries have depth 0, like
    /// the root tree of a commit.
    #[allow(clippy::too_many_arguments)]
    fn walk_tree_filtered(
        &self,
        id: ObjectId,
        path: &[u8],
        provided: bool,
        filter: &mut FilterState<'_>,
        wants_size: bool,
        reader: &IdSet,
        state: &mut WalkState,
        out: &mut Vec<ListedObject>,
    ) -> Result<(), WriteError> {
        fn push(
            state: &mut WalkState,
            out: &mut Vec<ListedObject>,
            id: ObjectId,
            kind: ObjectKind,
            name: &[u8],
        ) {
            if state.listed.insert(id) {
                out.push(ListedObject {
                    name_hash: name_hash(name),
                    ..ListedObject::new(id, kind)
                });
            }
        }
        if reader.contains(&id) || (state.seen.contains(&id) && !state.revisit.contains(&id)) {
            return Ok(());
        }
        // A tree named as a tip is neither listed nor walked when a
        // `tree:<depth>` filter has met it as a root-level tree already
        // (below another tip), as git behaves.
        if provided && filter.visited_as_root(&id) {
            return Ok(());
        }
        // Met deeper down before: it is entered like any tree then, its
        // entries have depth 1 and not 0.
        let provided = provided && !filter.met_before(&id);
        let name = path;
        let entered = !provided;
        let v = if provided {
            Verdict {
                show: true,
                mark_seen: true,
                skip: false,
            }
        } else {
            filter.begin_tree(&id, path)
        };
        if v.mark_seen {
            state.seen.insert(id);
            state.revisit.remove(&id);
        }
        let end = |filter: &mut FilterState<'_>, state: &mut WalkState| {
            if entered && filter.end_tree() {
                state.revisit.insert(id);
            }
        };
        if v.skip {
            if v.show {
                push(state, out, id, ObjectKind::Tree, name);
            }
            end(filter, state);
            return Ok(());
        }
        let data = self.read_kind(&id, ObjectKind::Tree)?;
        if v.show {
            push(state, out, id, ObjectKind::Tree, name);
        }
        let mut pos = 0;
        while let Some(entry) = TreeIter::new(self.hash, &data[pos..]).next() {
            let entry = entry.map_err(|_| WriteError::Corrupt {
                id,
                kind: ObjectKind::Tree,
            })?;
            pos += entry.mode_digits.len() + entry.name.len() + 2 + self.hash.byte_len();
            let child = entry.oid;
            let mut sub = path.to_vec();
            if !sub.is_empty() {
                sub.push(b'/');
            }
            sub.extend_from_slice(entry.name);
            match entry.mode_bits & 0o170000 {
                0o160000 => {}
                0o040000 => {
                    self.walk_tree_filtered(
                        child, &sub, false, filter, wants_size, reader, state, out,
                    )?;
                }
                _ => {
                    if reader.contains(&child) || state.seen.contains(&child) {
                        continue;
                    }
                    let size = if wants_size {
                        match self.source.header(&child) {
                            Ok(Some((_, size))) => Some(size),
                            Ok(None) => return Err(WriteError::Missing(child)),
                            Err(e) => return Err(WriteError::read(child, e)),
                        }
                    } else {
                        None
                    };
                    let v = filter.blob(&child, &sub, size);
                    if v.mark_seen {
                        state.seen.insert(child);
                    }
                    if v.show {
                        push(state, out, child, ObjectKind::Blob, &sub);
                    }
                }
            }
        }
        end(filter, state);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_objects_filtered<S: ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    tips: &[Tip],
    sparse: bool,
    aggressive: bool,
    mut edge_objects: Option<&mut Vec<ListedObject>>,
    filter: Option<(&Compiled, &mut FilterState<'_>, &Filtered<'_>)>,
    unnamed_tips: &[ObjectId],
    leave_out: LeaveOut<'_>,
    tip_names: Option<&HashMap<ObjectId, Vec<u8>>>,
    release: Option<fn()>,
    cancel: Option<&rgit_progress::callback::Cancel>,
) -> Result<Vec<ListedObject>, WriteError> {
    let (omit, stop) = match leave_out {
        LeaveOut::Nothing => (None, None),
        LeaveOut::Objects(s) => (Some(s), None),
        LeaveOut::BestEffort(s) => (None, Some(s)),
    };
    let stops = |id: &ObjectId| stop.is_some_and(|s| s.contains(id));
    let mut w = Walker {
        source,
        hash,
        commits: HashMap::new(),
        unnamed: Default::default(),
        last: Default::default(),
        last_bytes: Default::default(),
        ticks: Default::default(),
        release,
        cancel,
    };

    // Sort the tips by type after peeling tags.
    let mut include_commits = Vec::new();
    let mut exclude_commits = Vec::new();
    let mut pending: Vec<ListedObject> = Vec::new(); // tags, trees, blobs named directly
    // Trees and blobs from tips nobody named: a filter applies to them.
    let unnamed_tips: IdSet = unnamed_tips.iter().copied().collect();
    let mut unnamed: IdSet = IdSet::default();
    let mut excluded_roots: Vec<(ObjectId, ObjectKind)> = Vec::new();
    for tip in tips {
        let (tags, id, kind) = w.peel(tip.id)?;
        if tip.exclude {
            match kind {
                ObjectKind::Commit => exclude_commits.push(id),
                _ => excluded_roots.push((id, kind)),
            }
            // Excluded tags themselves are not sent either.
            excluded_roots.extend(tags.iter().map(|t| (t.id, ObjectKind::Tag)));
            continue;
        }
        if unnamed_tips.contains(&tip.id) {
            unnamed.insert(id);
        } else {
            unnamed.remove(&id);
        }
        pending.extend(tags);
        match kind {
            ObjectKind::Commit => include_commits.push(id),
            _ => pending.push(ListedObject::new(id, kind)),
        }
    }

    // The commit walk: one queue for both sides, newest first. Exclusion
    // spreads from excluded commits to their parents; the walk ends as
    // soon as only excluded commits are left in the queue.
    let mut excluded: IdSet = IdSet::default();
    // Objects to leave out count as seen from the start: the walk neither
    // lists them nor goes past them.
    let mut seen: IdSet = omit
        .map(|s| s.iter().copied().collect())
        .unwrap_or_default();
    let mut in_queue: IdSet = IdSet::default();
    let mut queue = BinaryHeap::new();
    let mut seq = 0u64;
    let mut included_in_queue = 0usize;
    for (ids, exclude) in [(&exclude_commits, true), (&include_commits, false)] {
        for id in ids.iter() {
            if exclude {
                mark_excluded(&w, *id, &mut excluded, &in_queue, &mut included_in_queue);
            }
            if seen.insert(*id) {
                // Missing objects on the excluded side are ignored (the
                // other side has them; we may have only part of them).
                let time = match w.commit(id) {
                    Ok(c) => c.time,
                    Err(_) if exclude => continue,
                    Err(e) => return Err(e),
                };
                queue.push(Queued { time, seq, id: *id });
                seq += 1;
                in_queue.insert(*id);
                if !excluded.contains(id) {
                    included_in_queue += 1;
                }
            }
        }
    }
    let mut popped = Vec::new();
    let mut slop = SLOP;
    while let Some(Queued { id, time, .. }) = queue.pop() {
        in_queue.remove(&id);
        let is_excluded = excluded.contains(&id);
        if !is_excluded {
            included_in_queue -= 1;
            popped.push(id);
        }
        let parents = if stops(&id) {
            Vec::new()
        } else {
            w.commit(&id)?.parents.clone()
        };
        for p in parents {
            if is_excluded {
                mark_excluded(&w, p, &mut excluded, &in_queue, &mut included_in_queue);
            }
            if seen.insert(p) {
                let time = match w.commit(&p) {
                    Ok(c) => c.time,
                    Err(_) if excluded.contains(&p) => continue,
                    Err(WriteError::Missing(m)) if m == p => {
                        return Err(WriteError::MissingParent {
                            commit: id,
                            parent: p,
                        });
                    }
                    Err(e) => return Err(e),
                };
                queue.push(Queued { time, seq, id: p });
                seq += 1;
                in_queue.insert(p);
                if !excluded.contains(&p) {
                    included_in_queue += 1;
                }
            }
        }
        if !is_excluded {
            continue;
        }
        // Only excluded commits left: go on for a few more steps, in case
        // a commit with a wrong (too old) date hides an excluded path.
        let Some(head) = queue.peek() else {
            break;
        };
        if time <= head.time || included_in_queue > 0 {
            slop = SLOP;
            continue;
        }
        slop -= 1;
        if slop == 0 {
            break;
        }
    }
    let commits: Vec<ObjectId> = popped
        .iter()
        .copied()
        .filter(|id| !excluded.contains(id))
        .collect();

    // Objects the other side has: everything in the trees of the excluded
    // parents of the listed commits (the edge of the excluded history).
    let mut seen: IdSet = omit
        .or(stop)
        .map(|s| s.iter().copied().collect())
        .unwrap_or_default();
    let mut edges = IdSet::default();
    let mut edge_trees = Vec::new();
    for id in &popped {
        let listed = !excluded.contains(id);
        let parents = w.commit(id)?.parents.clone();
        for p in parents.iter().copied() {
            if excluded.contains(&p) && (listed || parents.len() > 1) && edges.insert(p) {
                // A shallow history may lack the excluded parent.
                if let Ok(c) = w.commit(&p) {
                    let tree = c.tree;
                    if sparse {
                        edge_trees.push(tree);
                    } else {
                        let _ = w.walk_tree(tree, &mut seen, edge_objects.as_deref_mut());
                    }
                }
            }
        }
    }
    // Aggressive: the trees of the excluded tips themselves (the other
    // side has them even when it lacks their parents).
    let tips_edge: &[ObjectId] = if aggressive { &exclude_commits } else { &[] };
    for &id in tips_edge {
        if edges.insert(id) {
            if let Ok(c) = w.commit(&id) {
                let tree = c.tree;
                let _ = w.walk_tree(tree, &mut seen, edge_objects.as_deref_mut());
            }
        }
    }
    if sparse && !edge_trees.is_empty() {
        let mut included = Vec::with_capacity(commits.len());
        for id in &commits {
            included.push(w.commit(id)?.tree);
        }
        w.mark_sparse(included, edge_trees, &mut seen, edge_objects.as_deref_mut())?;
    }
    for (id, kind) in excluded_roots {
        match kind {
            ObjectKind::Tree => w.walk_tree(id, &mut seen, edge_objects.as_deref_mut())?,
            _ => {
                seen.insert(id);
            }
        }
    }

    let mut out: Vec<ListedObject> = Vec::with_capacity(commits.len() * 4);
    let mut listed: IdSet = IdSet::default();
    if let Some((compiled, filter, extra)) = filter {
        // The tips are listed whatever the filter says.
        let provided: IdSet = include_commits.iter().copied().collect();
        let all_commits = filter.shows(ObjectKind::Commit);
        for id in &commits {
            if all_commits || provided.contains(id) {
                out.push(ListedObject::new(*id, ObjectKind::Commit));
            }
        }
        let wants_size = compiled.blob_limit.is_some();
        // The objects named as tips, in their order. A tree or blob from
        // a tip nobody named goes through the filter like the root tree
        // (or a file in the root tree) of a commit.
        let mut state = WalkState::default();
        // The root tree of a listed commit is not given by the user even
        // when a tip names it too.
        let mut commit_roots: IdSet = IdSet::default();
        for id in &commits {
            commit_roots.insert(w.commit(id)?.tree);
        }
        for o in pending {
            let named = !unnamed.contains(&o.id) && !commit_roots.contains(&o.id);
            match o.kind {
                ObjectKind::Tree => {
                    let path = if named {
                        extra.tip_names.get(&o.id).cloned().unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    w.walk_tree_filtered(
                        o.id, &path, named, filter, wants_size, &seen, &mut state, &mut out,
                    )?;
                }
                ObjectKind::Blob if !named => {
                    if seen.contains(&o.id) || state.seen.contains(&o.id) {
                        continue;
                    }
                    let size = if wants_size {
                        match w.source.header(&o.id) {
                            Ok(Some((_, size))) => Some(size),
                            Ok(None) => return Err(WriteError::Missing(o.id)),
                            Err(e) => return Err(WriteError::read(o.id, e)),
                        }
                    } else {
                        None
                    };
                    let v = filter.blob(&o.id, b"", size);
                    if v.mark_seen {
                        state.seen.insert(o.id);
                    }
                    if v.show && state.listed.insert(o.id) {
                        out.push(o);
                    }
                }
                _ => {
                    if !seen.contains(&o.id)
                        && !state.seen.contains(&o.id)
                        && state.listed.insert(o.id)
                    {
                        out.push(o);
                    }
                }
            }
        }
        if filter.walks_trees() {
            for id in commits.iter().filter(|id| !stops(id)) {
                let tree = w.commit(id)?.tree;
                w.walk_tree_filtered(
                    tree, b"", false, filter, wants_size, &seen, &mut state, &mut out,
                )?;
            }
        }
        return Ok(out);
    }
    for id in &commits {
        out.push(ListedObject::new(*id, ObjectKind::Commit));
    }
    // The tips in the order given: a tree is followed by what is in it.
    for o in pending {
        let name: &[u8] = tip_names
            .and_then(|n| n.get(&o.id))
            .map_or(&[], |n| n.as_slice());
        match o.kind {
            ObjectKind::Tree => {
                // What is in a tree named as a tip is named from the tree.
                if !seen.contains(&o.id) {
                    w.unnamed.borrow_mut().insert(o.id, out.len());
                }
                w.walk_named_tree(o.id, b"", &mut seen, Some(&mut out))?;
            }
            _ => {
                if !seen.contains(&o.id) && listed.insert(o.id) {
                    seen.insert(o.id);
                    if name.is_empty() {
                        w.unnamed.borrow_mut().insert(o.id, out.len());
                    }
                    out.push(ListedObject {
                        name_hash: name_hash(name),
                        ..o
                    });
                }
            }
        }
    }
    for id in commits.iter().filter(|id| !stops(id)) {
        let tree = w.commit(id)?.tree;
        w.walk_tree(tree, &mut seen, Some(&mut out))?;
    }
    Ok(out)
}

/// The objects the annotated tags among `objects` point to, read from
/// `source` (tags that cannot be read or parsed are left out), for
/// [`pack_order`]. Lists keep them in a map on the side: there are few
/// tags, and a target in every [`ListedObject`] would nearly double its
/// size.
pub fn tag_targets<S: ObjectSource + ?Sized>(
    source: &S,
    objects: &[ListedObject],
) -> OidMap<ObjectId> {
    let mut out = OidMap::default();
    for o in objects.iter().filter(|o| o.kind == ObjectKind::Tag) {
        if out.contains_key(&o.id) {
            continue;
        }
        if let Ok(Some(obj)) = source.read(&o.id)
            && let Ok(target) = Tag::parse(o.id.kind(), &obj.data).and_then(|t| t.object())
        {
            out.insert(o.id, target);
        }
    }
    out
}

/// Rearrange `objects` into pack order (see [`pack_order_tagged`]), taking
/// as the objects the tags point to those of the annotated tags among
/// `objects`. `tag_targets` tells what the annotated tags point to (see
/// [`tag_targets`]).
pub fn pack_order(objects: &[ListedObject], tag_targets: &OidMap<ObjectId>) -> Vec<ListedObject> {
    let mut tagged = rgit_hash::OidSet::default();
    for t in tag_targets.keys() {
        tagged.insert(peel_tag(tag_targets, *t));
    }
    pack_order_tagged(objects, tag_targets, &tagged)
}

fn peel_tag(tag_targets: &OidMap<ObjectId>, mut id: ObjectId) -> ObjectId {
    let mut hops = 0usize;
    while let Some(t) = tag_targets.get(&id) {
        id = *t;
        hops += 1;
        if hops > tag_targets.len() {
            break;
        }
    }
    id
}

/// Rearrange `objects` into pack order, as git writes them: first the
/// objects up to the first one that a tag under `refs/tags/` points to
/// (`tagged`: what those references peel to), then the tagged objects,
/// then the annotated tags (each with the tags it points to), the
/// remaining commits and finally the trees and the rest in list order
/// (the pack writer writes the trees ahead of the rest); the relative
/// order inside each group is kept. Duplicates are dropped.
pub fn pack_order_tagged(
    objects: &[ListedObject],
    tag_targets: &OidMap<ObjectId>,
    tagged: &rgit_hash::OidSet,
) -> Vec<ListedObject> {
    let mut seen = rgit_hash::OidSet::with_capacity_and_hasher(objects.len(), Default::default());
    let unique: Vec<&ListedObject> = objects.iter().filter(|o| seen.insert(o.id)).collect();
    seen.clear();
    let in_list: rgit_hash::OidSet = unique.iter().map(|o| o.id).collect();
    let mut out: Vec<ListedObject> = Vec::with_capacity(unique.len());
    let mut add = |o: &ListedObject, phase: Phase, seen: &mut rgit_hash::OidSet| {
        if seen.insert(o.id) {
            out.push(ListedObject { phase, ..*o });
        }
    };
    let mut at = 0;
    while at < unique.len() && !tagged.contains(&unique[at].id) {
        add(unique[at], Phase::Lead, &mut seen);
        at += 1;
    }
    for o in &unique[at..] {
        if tagged.contains(&o.id) {
            add(o, Phase::Lead, &mut seen);
        }
    }
    let by_id: HashMap<ObjectId, &ListedObject> = if tag_targets.is_empty() {
        HashMap::new()
    } else {
        unique.iter().map(|o| (o.id, *o)).collect()
    };
    for o in unique.iter().filter(|o| o.kind == ObjectKind::Tag) {
        // The tag, then the tags it points to.
        let mut id = o.id;
        let mut hops = 0usize;
        loop {
            match by_id.get(&id) {
                Some(t) if t.kind == ObjectKind::Tag => add(t, Phase::Lead, &mut seen),
                _ => break,
            }
            match tag_targets.get(&id) {
                Some(next) if in_list.contains(next) && hops <= tag_targets.len() => {
                    id = *next;
                    hops += 1;
                }
                _ => break,
            }
        }
    }
    for o in unique.iter().filter(|o| o.kind == ObjectKind::Commit) {
        add(o, Phase::Middle, &mut seen);
    }
    // The trees and the rest in list order: the trees that are not deltas
    // are written in the first run, the others with their families.
    for o in &unique {
        let phase = if o.kind == ObjectKind::Tree {
            Phase::Middle
        } else {
            Phase::Rest
        };
        add(o, phase, &mut seen);
    }
    out
}

/// Mark `id` excluded, and the parents of every newly excluded commit
/// whose parents are known.
fn mark_excluded<S: ObjectSource + ?Sized>(
    w: &Walker<'_, S>,
    id: ObjectId,
    excluded: &mut IdSet,
    in_queue: &IdSet,
    included_in_queue: &mut usize,
) {
    let mut stack = vec![id];
    while let Some(id) = stack.pop() {
        if !excluded.insert(id) {
            continue;
        }
        if in_queue.contains(&id) {
            *included_in_queue -= 1;
        }
        if let Some(c) = w.commits.get(&id) {
            stack.extend(c.parents.iter().copied());
        }
    }
}

/// Look up the type of each id, for packing a plain object list. Unknown
/// ids are an error. (`_hash` is not needed any more: tag targets are
/// read by [`tag_targets`].)
///
/// Large lists are looked up by several threads: finding the type of a
/// packed delta means following its chain of bases.
pub fn describe<S: ObjectSource + Sync + ?Sized>(
    source: &S,
    _hash: HashKind,
    ids: &[ObjectId],
) -> Result<Vec<ListedObject>, WriteError> {
    const CHUNK: usize = 1 << 14;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    if ids.len() <= CHUNK || threads <= 1 {
        return describe_serial(source, ids);
    }
    let chunk = ids.len().div_ceil(threads).max(CHUNK);
    std::thread::scope(|s| {
        let handles: Vec<_> = ids
            .chunks(chunk)
            .map(|part| s.spawn(move || describe_serial(source, part)))
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for h in handles {
            out.extend(h.join().expect("describe thread")?);
        }
        Ok(out)
    })
}

fn describe_serial<S: ObjectSource + ?Sized>(
    source: &S,
    ids: &[ObjectId],
) -> Result<Vec<ListedObject>, WriteError> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let kind = match source.kind(id) {
            Ok(Some(k)) => k,
            Ok(None) => return Err(WriteError::Missing(*id)),
            Err(e) => return Err(WriteError::read(*id, e)),
        };
        out.push(ListedObject::new(*id, kind));
    }
    Ok(out)
}
