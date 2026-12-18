// SPDX-License-Identifier: MIT

//! Applying an [`ObjectFilter`] during an object walk, object by object
//! (`rev-list --objects --filter`, `pack-objects --filter`).
//!
//! Written from `Documentation/rev-list-options.adoc` (`--filter`,
//! `--filter-print-omitted`, `--filter-provided-objects`) and the output
//! of `git rev-list` 2.56. The walker asks a [`FilterState`] about every
//! object it reaches and gets a [`Verdict`]: whether to show the object,
//! whether to remember it as seen (so a later visit is skipped) and, for a
//! tree, whether to skip its entries.
//!
//! - `blob:none`, `blob:limit=<n>`: blobs (of at least `n` bytes) are
//!   omitted; trees are walked once.
//! - `tree:<depth>`: trees and blobs at `depth` or deeper are omitted (a
//!   commit's root tree has depth 0). An object counts at the smallest
//!   depth it is found at: an omitted object found again higher up is
//!   shown then, and a tree is walked again when found higher up than
//!   before. The entries of an omitted tree are skipped, unless omitted
//!   objects are collected and the tree is new.
//! - `object:type=<type>`: only objects of that type are shown; nothing
//!   counts as omitted.
//! - `sparse:oid=<blob>`: a blob is shown when the sparse-checkout
//!   patterns include its path (the last matching pattern decides, a path
//!   no pattern matches inherits the decision of its directory; the root
//!   is excluded).
//! - `combine:`: an object is shown when every filter shows it, a tree
//!   skipped when every filter skips it.
//!
//! Omitted objects are collected per filter; an object shown later (found
//! again at a place where it passes) is not omitted, so the caller reports
//! [`FilterState::omitted`] minus what it showed.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use rgit_hash::ObjectId;

use super::ObjectFilter;
use super::omit_set::OmitSet;
use crate::ObjectKind;

/// The sparse-checkout patterns of a `sparse:oid=` filter.
pub trait SparsePatterns {
    /// Whether the patterns include (`Some(true)`) or exclude
    /// (`Some(false)`) `path`, or say nothing about it (`None`).
    fn decide(&self, path: &[u8], is_dir: bool) -> Option<bool>;
}

/// Reads the patterns of `sparse:oid=<blob-ish>` (the argument).
pub type SparseLoader<'a, 'p, E> = dyn FnMut(&str) -> Result<Box<dyn SparsePatterns + 'p>, E> + 'a;

/// What the walker does with an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// List the object.
    pub show: bool,
    /// Remember the object as seen: later visits are skipped.
    pub mark_seen: bool,
    /// For a tree: do not walk its entries.
    pub skip: bool,
}

impl Verdict {
    const SHOW: Verdict = Verdict {
        show: true,
        mark_seen: true,
        skip: false,
    };
    const NOTHING: Verdict = Verdict {
        show: false,
        mark_seen: false,
        skip: false,
    };
    /// Left out, and not visited again.
    const OMIT: Verdict = Verdict {
        show: false,
        mark_seen: true,
        skip: false,
    };
}

/// Whether a tree that was visited again is visited again.
const PROPAGATE: bool = true;

enum Node<'p> {
    BlobLimit(u64),
    Tree {
        limit: u64,
        /// The depth of the tree being entered (provided trees do not
        /// count).
        depth: u64,
        /// The smallest depth each tree was found at.
        seen_at: HashMap<ObjectId, u64>,
    },
    Type(ObjectKind),
    Sparse {
        patterns: Box<dyn SparsePatterns + 'p>,
        /// The trees being walked: the inherited decision, and whether a
        /// blob below was left out for now.
        stack: Vec<(bool, bool)>,
        /// The trees listed already: a tree visited again is not listed
        /// again. The `sparse:oid=` filters of one filter share it: a tree
        /// one of them has listed is not listed by another.
        shown: Rc<RefCell<HashSet<ObjectId>>>,
    },
    Combine {
        subs: Vec<FilterState<'p>>,
        /// Per filter: the objects it has marked seen (it is not asked
        /// about them again).
        seen: Vec<HashSet<ObjectId>>,
        /// Per filter: the number of trees being walked when it said to
        /// skip the entries of one (it is not asked about anything until
        /// the walk is out of that tree), if it did.
        skipping: Vec<Option<usize>>,
        /// The trees being walked: per filter, whether it was asked
        /// about the tree (and is told when the walk is out of it).
        frames: Vec<(ObjectId, Vec<bool>)>,
    },
}

/// What a filter inside `combine:` says about what it is not asked about
/// because it wanted the entries of a tree skipped.
const HIDDEN: Verdict = Verdict {
    show: false,
    mark_seen: false,
    skip: true,
};

/// The state of one filter during a walk. See the module documentation.
pub struct FilterState<'p> {
    node: Node<'p>,
    /// The omitted objects, when they are collected.
    omits: Option<OmitSet>,
}

impl std::fmt::Debug for FilterState<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilterState")
            .field("omitted", &self.omits.as_ref().map(OmitSet::len))
            .finish_non_exhaustive()
    }
}

impl<'p> FilterState<'p> {
    /// The state for `filter`. `collect` keeps the omitted objects (and
    /// makes the walk enter omitted trees to find them). `sparse` reads
    /// the patterns of a `sparse:oid=<blob-ish>` filter.
    pub fn new<E>(
        filter: &ObjectFilter,
        collect: bool,
        sparse: &mut SparseLoader<'_, 'p, E>,
    ) -> Result<FilterState<'p>, E> {
        Self::build(filter, collect, sparse, &Rc::default())
    }

    fn build<E>(
        filter: &ObjectFilter,
        collect: bool,
        sparse: &mut SparseLoader<'_, 'p, E>,
        shown: &Rc<RefCell<HashSet<ObjectId>>>,
    ) -> Result<FilterState<'p>, E> {
        let node = match filter {
            ObjectFilter::BlobNone => Node::BlobLimit(0),
            ObjectFilter::BlobLimit(n) => Node::BlobLimit(*n),
            ObjectFilter::TreeDepth(n) => Node::Tree {
                limit: *n,
                depth: 0,
                seen_at: HashMap::new(),
            },
            ObjectFilter::ObjectType(k) => Node::Type(*k),
            ObjectFilter::SparseOid(spec) => Node::Sparse {
                patterns: sparse(spec)?,
                stack: Vec::new(),
                shown: Rc::clone(shown),
            },
            ObjectFilter::Combine(subs) => {
                let mut states = Vec::new();
                for s in subs {
                    states.push(FilterState::build(s, collect, sparse, shown)?);
                }
                Node::Combine {
                    seen: vec![HashSet::new(); states.len()],
                    skipping: vec![None; states.len()],
                    frames: Vec::new(),
                    subs: states,
                }
            }
        };
        Ok(FilterState {
            node,
            omits: (collect && !matches!(filter, ObjectFilter::Combine(_))).then(OmitSet::new),
        })
    }

    /// Whether a commit or tag reached by the walk is shown.
    pub fn shows(&self, kind: ObjectKind) -> bool {
        match &self.node {
            Node::Type(k) => *k == kind,
            Node::Combine { subs, .. } => subs.iter().all(|s| s.shows(kind)),
            _ => true,
        }
    }

    /// Whether trees need to be walked at all (`object:type=commit` and
    /// `=tag` need no trees).
    pub fn walks_trees(&self) -> bool {
        match &self.node {
            Node::Type(k) => matches!(k, ObjectKind::Tree | ObjectKind::Blob),
            Node::Combine { subs, .. } => subs.iter().any(FilterState::walks_trees),
            _ => true,
        }
    }

    /// Whether the filter has met the tree already: a `tree:<depth>`
    /// filter at depth 0 (where the entries of a tree named as a tip are),
    /// a filter inside `combine:` at all (it has marked the tree seen). A
    /// tree named as a tip afterwards is skipped.
    pub fn visited_as_root(&self, id: &ObjectId) -> bool {
        match &self.node {
            Node::Tree { seen_at, .. } => seen_at.get(id).is_some_and(|&d| d == 0),
            Node::Combine { subs, seen, .. } => {
                subs.iter().any(|s| s.visited_as_root(id)) || seen.iter().any(|s| s.contains(id))
            }
            _ => false,
        }
    }

    /// Whether a `tree:<depth>` filter (alone or in a `combine:`) has met
    /// the tree at some depth.
    pub fn met_before(&self, id: &ObjectId) -> bool {
        match &self.node {
            Node::Tree { seen_at, .. } => seen_at.contains_key(id),
            Node::Combine { subs, .. } => subs.iter().any(|s| s.met_before(id)),
            _ => false,
        }
    }

    fn omit(&mut self, id: &ObjectId) {
        if let Some(o) = &mut self.omits {
            o.insert(*id);
        }
    }

    fn include(&mut self, id: &ObjectId) {
        if let Some(o) = &mut self.omits {
            o.remove(id);
        }
    }

    /// A tree at `path` (empty for a root tree) is reached. The walk
    /// calls [`end_tree`] when it is done with the tree, also when the
    /// verdict says to skip its entries.
    ///
    /// [`end_tree`]: FilterState::end_tree
    pub fn begin_tree(&mut self, id: &ObjectId, path: &[u8]) -> Verdict {
        let collect = self.omits.is_some();
        let mut omit = false;
        let mut include = false;
        let v = match &mut self.node {
            Node::BlobLimit(_) => Verdict::SHOW,
            Node::Type(k) => Verdict {
                show: *k == ObjectKind::Tree,
                mark_seen: true,
                skip: !matches!(k, ObjectKind::Tree | ObjectKind::Blob),
            },
            Node::Tree {
                limit,
                depth,
                seen_at,
            } => {
                let here = *depth;
                *depth += 1;
                if seen_at
                    .get(id)
                    .is_some_and(|&d| d <= here || here >= *limit)
                {
                    // Walked already at this depth or above, or too deep
                    // to hold anything but what the first visit omitted.
                    return Verdict {
                        show: false,
                        mark_seen: false,
                        skip: true,
                    };
                }
                seen_at.insert(*id, here);
                if here >= *limit {
                    omit = true;
                    Verdict {
                        show: false,
                        mark_seen: false,
                        skip: !collect,
                    }
                } else {
                    include = true;
                    Verdict {
                        show: true,
                        mark_seen: false,
                        skip: false,
                    }
                }
            }
            Node::Sparse {
                patterns,
                stack,
                shown,
            } => {
                let parent = stack.last().is_some_and(|f| f.0);
                let decision = if path.is_empty() {
                    parent
                } else {
                    patterns.decide(path, true).unwrap_or(parent)
                };
                stack.push((decision, false));
                Verdict {
                    show: shown.borrow_mut().insert(*id),
                    mark_seen: true,
                    skip: false,
                }
            }
            Node::Combine {
                subs,
                seen,
                skipping,
                frames,
            } => {
                let mut all = Verdict::SHOW;
                all.skip = true;
                let mut asked = Vec::with_capacity(subs.len());
                for (i, s) in subs.iter_mut().enumerate() {
                    let v = if skipping[i].is_some() {
                        asked.push(false);
                        HIDDEN
                    } else if seen[i].contains(id) {
                        asked.push(false);
                        Verdict::NOTHING
                    } else {
                        asked.push(true);
                        let v = s.begin_tree(id, path);
                        if v.mark_seen {
                            seen[i].insert(*id);
                        }
                        if v.skip {
                            skipping[i] = Some(frames.len());
                        }
                        v
                    };
                    all.show &= v.show;
                    all.mark_seen &= v.mark_seen;
                    all.skip &= v.skip;
                }
                frames.push((*id, asked));
                all
            }
        };
        if omit {
            self.omit(id);
        } else if include {
            self.include(id);
        }
        v
    }

    /// The walk is done with a tree [`begin_tree`] was called for.
    ///
    /// [`begin_tree`]: FilterState::begin_tree
    ///
    /// Returns whether the tree is to be visited again when it is found
    /// elsewhere (some blob below it was left out, for the place it was
    /// found at).
    pub fn end_tree(&mut self) -> bool {
        match &mut self.node {
            Node::Tree { depth, .. } => {
                *depth = depth.saturating_sub(1);
                false
            }
            Node::Sparse { stack, .. } => {
                let (_, partial) = stack.pop().unwrap_or((false, false));
                if partial && let Some(parent) = stack.last_mut() {
                    parent.1 |= PROPAGATE;
                }
                partial
            }
            Node::Combine {
                subs,
                seen,
                skipping,
                frames,
            } => {
                let Some((id, asked)) = frames.pop() else {
                    return false;
                };
                let mut again = false;
                for (i, s) in subs.iter_mut().enumerate() {
                    if skipping[i] == Some(frames.len()) {
                        skipping[i] = None;
                    }
                    if asked.get(i).copied().unwrap_or(false) && s.end_tree() {
                        again = true;
                        seen[i].remove(&id);
                    }
                }
                again
            }
            _ => false,
        }
    }

    /// A blob at `path` of `size` bytes (when known) is reached.
    pub fn blob(&mut self, id: &ObjectId, path: &[u8], size: Option<u64>) -> Verdict {
        let mut omit = false;
        let mut include = false;
        let v = match &mut self.node {
            Node::BlobLimit(limit) => {
                if size.is_some_and(|s| s >= *limit) || *limit == 0 {
                    omit = true;
                    Verdict::OMIT
                } else {
                    Verdict::SHOW
                }
            }
            Node::Type(k) => Verdict {
                show: *k == ObjectKind::Blob,
                mark_seen: true,
                skip: false,
            },
            Node::Tree { limit, depth, .. } => {
                if *depth >= *limit {
                    omit = true;
                    Verdict::NOTHING
                } else {
                    include = true;
                    Verdict::SHOW
                }
            }
            Node::Sparse {
                patterns, stack, ..
            } => {
                let parent = stack.last().is_some_and(|f| f.0);
                if patterns.decide(path, false).unwrap_or(parent) {
                    include = true;
                    Verdict::SHOW
                } else {
                    omit = true;
                    if let Some(frame) = stack.last_mut() {
                        frame.1 = true;
                    }
                    Verdict::NOTHING
                }
            }
            Node::Combine {
                subs,
                seen,
                skipping,
                ..
            } => {
                let mut all = Verdict::SHOW;
                for (i, s) in subs.iter_mut().enumerate() {
                    let v = if skipping[i].is_some() {
                        HIDDEN
                    } else if seen[i].contains(id) {
                        Verdict::NOTHING
                    } else {
                        let v = s.blob(id, path, size);
                        if v.mark_seen {
                            seen[i].insert(*id);
                        }
                        v
                    };
                    all.show &= v.show;
                    all.mark_seen &= v.mark_seen;
                }
                all
            }
        };
        if omit {
            self.omit(id);
        } else if include {
            self.include(id);
        }
        v
    }

    /// The objects some filter left out, in the order git prints them.
    /// (Objects shown at another place are not among them.)
    pub fn omitted(&self) -> Vec<ObjectId> {
        self.omit_set().iter().copied().collect()
    }

    fn omit_set(&self) -> OmitSet {
        match &self.node {
            Node::Combine { subs, .. } => {
                let mut all = OmitSet::new();
                for s in subs {
                    for id in s.omit_set().iter() {
                        all.insert(*id);
                    }
                }
                all
            }
            _ => self.omits.clone().unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgit_hash::HashKind;

    fn id(n: u8) -> ObjectId {
        ObjectId::from_bytes(HashKind::Sha1, &[n; 20]).unwrap()
    }

    struct Dir1;
    impl SparsePatterns for Dir1 {
        fn decide(&self, path: &[u8], is_dir: bool) -> Option<bool> {
            (is_dir && path == b"dir1").then_some(true)
        }
    }

    fn state(spec: &str, collect: bool) -> FilterState<'static> {
        let f = ObjectFilter::parse(spec).unwrap();
        FilterState::new(&f, collect, &mut |_| -> Result<
            Box<dyn SparsePatterns>,
            (),
        > { Ok(Box::new(Dir1)) })
        .unwrap()
    }

    #[test]
    fn blob_limit() {
        let mut s = state("blob:limit=10", true);
        assert!(s.begin_tree(&id(1), b"").show);
        assert!(s.blob(&id(2), b"a", Some(9)).show);
        assert!(!s.blob(&id(3), b"b", Some(10)).show);
        assert_eq!(s.omitted(), vec![id(3)]);
    }

    #[test]
    fn tree_depth_counts_the_smallest_depth() {
        let mut s = state("tree:2", false);
        assert!(s.begin_tree(&id(1), b"").show);
        let deep = s.begin_tree(&id(2), b"a");
        assert!(deep.show && !deep.skip);
        assert!(!s.blob(&id(3), b"a/x", None).show);
        s.end_tree();
        // The same blob higher up is shown after all.
        assert!(s.blob(&id(3), b"x", None).show);
        // A tree omitted and not collected is skipped.
        s.begin_tree(&id(2), b"a");
        let v = s.begin_tree(&id(4), b"a/b");
        assert!(!v.show && v.skip);
    }

    #[test]
    fn combine_skips_only_when_all_skip() {
        let mut s = state("combine:tree:1+tree:3", false);
        assert!(s.begin_tree(&id(1), b"").show);
        let v = s.begin_tree(&id(2), b"d");
        assert!(!v.show);
        assert!(!v.skip);
    }

    #[test]
    fn sparse_inherits_directory_decisions() {
        let mut s = state("sparse:oid=x", true);
        assert!(s.begin_tree(&id(1), b"").show);
        assert!(!s.blob(&id(2), b"top", None).show);
        assert!(s.begin_tree(&id(3), b"dir1").show);
        assert!(s.blob(&id(4), b"dir1/f", None).show);
        s.end_tree();
        s.end_tree();
        assert_eq!(s.omitted(), vec![id(2)]);
    }

    #[test]
    fn object_type() {
        let s = state("object:type=blob", false);
        assert!(!s.shows(ObjectKind::Commit));
        let mut s = state("object:type=commit", false);
        assert!(s.shows(ObjectKind::Commit));
        assert!(s.begin_tree(&id(1), b"").skip);
    }
}
