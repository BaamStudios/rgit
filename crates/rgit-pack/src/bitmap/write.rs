// SPDX-License-Identifier: MIT

//! Building `.bitmap` files.
//!
//! The layout is in `Documentation/technical/bitmap-format.adoc`. The
//! choices git makes that the format leaves open were determined from the
//! git binary (2.56):
//!
//! - **Selection.** The candidate commits are sorted by committer date,
//!   newest first (stable, so equal dates keep pack order). Then a series
//!   of windows is laid over the list: position `i` (0-based) starts a
//!   window of `offset(i) + 1` commits, where `offset(i)` is 0 up to
//!   position 100, then `min(i - 100, 100)`, and from position 20100 on
//!   `min(i - 20000, 5000)`. A window that does not fit completely is
//!   dropped. From each window the last commit is selected, unless the
//!   window holds a preferred tip (`pack.preferBitmapTips`): then the
//!   first of those.
//! - **Order and XOR.** Entries are written oldest selection first. Each
//!   bitmap is XORed with the one among the previous ten entries that
//!   gives the smallest EWAH form (the nearest on ties), if that is
//!   strictly smaller than the bitmap on its own.
//! - **Sizes.** Commit bitmaps have as many words as the object count
//!   needs (`bits` = words * 64); type bitmaps end at their last set bit.
//! - **Name hashes** are those of the path an object is first found under
//!   when the trees of the commits are walked in pack order (depth first,
//!   entries in tree order).

use std::collections::{HashMap, HashSet};

use rgit_hash::{HashKind, Hasher, ObjectId, OidMap, OidSet};
use rgit_object::{Commit, Tag, TreeIter};

use super::{
    Bitmap, FLAG_FULL_DAG, FLAG_HASH_CACHE, FLAG_LOOKUP_TABLE, FLAG_PSEUDO_MERGES, SIGNATURE,
    name_hash_v1, name_hash_v1_continue, pseudo, type_slot,
};
use crate::ObjectKind;
use crate::write::ObjectSource;

/// How many earlier bitmaps are tried as XOR bases.
const XOR_WINDOW: usize = 10;

/// Options of [`serialize`].
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// `pack.writeBitmapHashCache` (default true).
    pub hash_cache: bool,
    /// `pack.writeBitmapLookupTable` (default false).
    pub lookup_table: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            hash_cache: true,
            lookup_table: false,
        }
    }
}

/// Errors of building bitmaps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    /// An object reachable from a selected commit is not among the
    /// objects of the pack (MIDX).
    Missing(ObjectId),
    /// An object could not be read or parsed.
    Read(ObjectId, String),
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildError::Missing(id) => write!(f, "object {} is missing", id.to_hex()),
            BuildError::Read(id, e) => write!(f, "unable to read {}: {e}", id.to_hex()),
        }
    }
}

impl std::error::Error for BuildError {}

/// The window that starts at sorted position `i` has `offset(i) + 1`
/// commits.
pub fn window_offset(i: usize) -> usize {
    if i <= 100 {
        0
    } else if i > 20100 {
        (i - 20000).min(5000)
    } else {
        (i - 100).min(100)
    }
}

/// Select the commits that get bitmaps. `commits` are the candidates in
/// pack order with their committer dates and whether they are merges;
/// `preferred` tells the preferred tips. Returns indices into `commits`,
/// newest first. In each window the first preferred tip wins, else the
/// last merge, else the last commit.
pub fn select_commits(
    commits: &[(ObjectId, i64, bool)],
    preferred: &dyn Fn(&ObjectId) -> bool,
) -> Vec<usize> {
    // Newest first; git leaves commits of the same date to the C
    // library's `qsort` (pack order with glibc, the quicksort's order on
    // macOS).
    let mut sorted: Vec<usize> = (0..commits.len()).collect();
    rgit_fs::qsort::system_qsort_by(&mut sorted, |&a, &b| commits[b].1.cmp(&commits[a].1));
    let mut out = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let off = window_offset(i);
        if i + off >= sorted.len() {
            break;
        }
        let window = &sorted[i..=i + off];
        let mut pick = window[off];
        for &c in window {
            if preferred(&commits[c].0) {
                pick = c;
                break;
            }
            if commits[c].2 {
                pick = c;
            }
        }
        out.push(pick);
        i += off + 1;
    }
    out
}

/// What the walk needs to know about a commit or tree.
enum Node {
    Commit {
        tree: ObjectId,
        parents: Vec<ObjectId>,
        /// Committer date (0 if it has none).
        date: i64,
    },
    /// The raw tree, parsed where it is walked (no copy of every name).
    Tree(Vec<u8>),
    Tag(ObjectId),
    Blob,
}

/// Reads the commits and trees of the walk; caches the commits.
pub struct Graph<'a, S: ObjectSource + ?Sized> {
    source: &'a S,
    hash: HashKind,
    nodes: OidMap<std::sync::Arc<Node>>,
}

impl<'a, S: ObjectSource + ?Sized> Graph<'a, S> {
    /// A graph reading from `source`.
    pub fn new(source: &'a S, hash: HashKind) -> Graph<'a, S> {
        Graph {
            source,
            hash,
            nodes: HashMap::default(),
        }
    }

    fn node(
        &mut self,
        id: &ObjectId,
        kind: ObjectKind,
    ) -> Result<std::sync::Arc<Node>, BuildError> {
        if let Some(n) = self.nodes.get(id) {
            return Ok(n.clone());
        }
        if kind == ObjectKind::Blob {
            return Ok(std::sync::Arc::new(Node::Blob));
        }
        let obj = self
            .source
            .read(id)
            .map_err(|e| BuildError::Read(*id, e.to_string()))?
            .ok_or(BuildError::Missing(*id))?;
        let bad = || BuildError::Read(*id, "corrupt object".into());
        let node = match obj.kind {
            ObjectKind::Commit => {
                let c = Commit::parse(self.hash, &obj.data).map_err(|_| bad())?;
                Node::Commit {
                    tree: c.tree().map_err(|_| bad())?,
                    parents: c.parents().map_err(|_| bad())?,
                    date: c
                        .committer()
                        .and_then(|s| s.time())
                        .map_or(0, |t| t.seconds),
                }
            }
            ObjectKind::Tree => Node::Tree(obj.data),
            ObjectKind::Tag => {
                let t = Tag::parse(self.hash, &obj.data).map_err(|_| bad())?;
                Node::Tag(t.object().map_err(|_| bad())?)
            }
            ObjectKind::Blob => Node::Blob,
        };
        let node = std::sync::Arc::new(node);
        // Trees are not kept: all trees of a large history do not fit in
        // memory with their entries, and each is walked about once per
        // bitmap at most (the bitmaps of older selected commits stop the
        // walk at their commits). Commits and tags are small.
        if matches!(*node, Node::Commit { .. } | Node::Tag(_)) {
            self.nodes.insert(*id, node.clone());
        }
        Ok(node)
    }

    /// The committer date of `commit` (0 if it has none).
    pub fn commit_date(&self, commit: &ObjectId) -> Result<i64, BuildError> {
        if let Some(node) = self.nodes.get(commit)
            && let Node::Commit { date, .. } = **node
        {
            return Ok(date);
        }
        let obj = self
            .source
            .read(commit)
            .map_err(|e| BuildError::Read(*commit, e.to_string()))?
            .ok_or(BuildError::Missing(*commit))?;
        let c = Commit::parse(self.hash, &obj.data)
            .map_err(|_| BuildError::Read(*commit, "corrupt commit".into()))?;
        Ok(c.committer()
            .and_then(|s| s.time())
            .map_or(0, |t| t.seconds))
    }

    /// The root tree of `commit`.
    pub fn commit_tree(&mut self, commit: &ObjectId) -> Result<ObjectId, BuildError> {
        match &*self.node(commit, ObjectKind::Commit)? {
            Node::Commit { tree, .. } => Ok(*tree),
            _ => Err(BuildError::Read(*commit, "not a commit".into())),
        }
    }

    /// The objects `id` (a tree or a tag) refers to, in their order;
    /// gitlinks are left out. Nothing for commits and blobs.
    pub fn links(
        &mut self,
        id: &ObjectId,
        kind: ObjectKind,
    ) -> Result<Vec<(ObjectId, ObjectKind)>, BuildError> {
        if !matches!(kind, ObjectKind::Tree | ObjectKind::Tag) {
            return Ok(Vec::new());
        }
        Ok(match &*self.node(id, kind)? {
            Node::Tree(data) => {
                let mut out = Vec::new();
                tree_entries(self.hash, id, data, |oid, k, _| out.push((oid, k)))?;
                out
            }
            Node::Tag(target) => {
                let k = self
                    .source
                    .kind(target)
                    .map_err(|e| BuildError::Read(*target, e.to_string()))?
                    .ok_or(BuildError::Missing(*target))?;
                vec![(*target, k)]
            }
            _ => Vec::new(),
        })
    }

    /// Parents of `commit`.
    pub fn parents(&mut self, commit: &ObjectId) -> Result<Vec<ObjectId>, BuildError> {
        match &*self.node(commit, ObjectKind::Commit)? {
            Node::Commit { parents, .. } => Ok(parents.clone()),
            _ => Err(BuildError::Read(*commit, "not a commit".into())),
        }
    }

    /// Set in `bm` the bits of everything reachable from `start` that is
    /// not set yet. Commits for which `stored` has a bitmap contribute it
    /// instead of being walked. `bit_of` maps ids to bits (a missing id is an error, or
    /// added through `extend` when given).
    pub fn fill(
        &mut self,
        start: &[(ObjectId, ObjectKind)],
        bm: &mut Bitmap,
        stored: &mut dyn FnMut(&ObjectId) -> Option<std::sync::Arc<Bitmap>>,
        bit_of: &mut dyn FnMut(&ObjectId, ObjectKind) -> Option<usize>,
    ) -> Result<(), BuildError> {
        self.fill_with(start, bm, stored, bit_of, &mut |_, _| {})
    }

    /// [`Graph::fill`] that calls `on_commit` with the bit of every commit
    /// it walks (after setting it); the callback may add bits to `bm`.
    pub fn fill_with(
        &mut self,
        start: &[(ObjectId, ObjectKind)],
        bm: &mut Bitmap,
        stored: &mut dyn FnMut(&ObjectId) -> Option<std::sync::Arc<Bitmap>>,
        bit_of: &mut dyn FnMut(&ObjectId, ObjectKind) -> Option<usize>,
        on_commit: &mut dyn FnMut(usize, &mut Bitmap),
    ) -> Result<(), BuildError> {
        let mut stack: Vec<(ObjectId, ObjectKind)> = start.to_vec();
        while let Some((id, kind)) = stack.pop() {
            let bit = bit_of(&id, kind).ok_or(BuildError::Missing(id))?;
            if bm.get(bit) {
                continue;
            }
            if kind == ObjectKind::Commit
                && let Some(b) = stored(&id)
            {
                bm.or(&b);
                continue;
            }
            bm.set(bit);
            if kind == ObjectKind::Commit {
                on_commit(bit, bm);
            }
            match &*self.node(&id, kind)? {
                Node::Commit { tree, parents, .. } => {
                    stack.push((*tree, ObjectKind::Tree));
                    for p in parents.iter().rev() {
                        stack.push((*p, ObjectKind::Commit));
                    }
                }
                Node::Tree(data) => {
                    // Pushed in reverse, to be walked in tree order.
                    let first = stack.len();
                    tree_entries(self.hash, &id, data, |oid, k, _| stack.push((oid, k)))?;
                    stack[first..].reverse();
                }
                Node::Tag(target) => {
                    let k = self
                        .source
                        .kind(target)
                        .map_err(|e| BuildError::Read(*target, e.to_string()))?
                        .ok_or(BuildError::Missing(*target))?;
                    stack.push((*target, k));
                }
                Node::Blob => {}
            }
        }
        Ok(())
    }

    /// Name hashes (by bit) of the objects reached from the trees of
    /// `commits` (in the given order): the hash of the path each object is
    /// first found under. Objects not found keep 0.
    pub fn name_hashes(
        &mut self,
        commits: &[ObjectId],
        n: usize,
        bit_of: &dyn Fn(&ObjectId) -> Option<usize>,
    ) -> Result<Vec<u32>, BuildError> {
        let mut out = vec![0u32; n];
        // Objects of the pack are marked by bit, others by id.
        let mut seen_bits = vec![false; n];
        let mut seen_other: OidSet = OidSet::default();
        let mut seen = |id: &ObjectId| -> (bool, Option<usize>) {
            match bit_of(id) {
                Some(b) => (!std::mem::replace(&mut seen_bits[b], true), Some(b)),
                None => (seen_other.insert(*id), None),
            }
        };
        for c in commits {
            let tree = match &*self.node(c, ObjectKind::Commit)? {
                Node::Commit { tree, .. } => *tree,
                _ => continue,
            };
            if !seen(&tree).0 {
                continue;
            }
            // Depth first: per tree its entries with the name hashes of
            // their paths (the hash is a fold over the bytes of the path,
            // so it is continued from the tree's), and the next entry.
            let mut stack: Vec<(Vec<NamedEntry>, usize)> =
                vec![(self.named_entries(&tree, None)?, 0)];
            while let Some((entries, pos)) = stack.last_mut() {
                let Some(&(oid, is_tree, full)) = entries.get(*pos) else {
                    stack.pop();
                    continue;
                };
                *pos += 1;
                let (new, bit) = seen(&oid);
                if !new {
                    continue;
                }
                if let Some(b) = bit {
                    out[b] = full;
                }
                if is_tree {
                    let entries = self.named_entries(&oid, Some(full))?;
                    stack.push((entries, 0));
                }
            }
        }
        Ok(out)
    }
}

impl<S: ObjectSource + ?Sized> Graph<'_, S> {
    /// The entries of tree `id` with the name hashes of their paths, given
    /// the hash of the tree's path (`None` for a root tree).
    fn named_entries(
        &mut self,
        id: &ObjectId,
        path: Option<u32>,
    ) -> Result<Vec<NamedEntry>, BuildError> {
        let mut out = Vec::new();
        if let Node::Tree(data) = &*self.node(id, ObjectKind::Tree)? {
            let prefix = path.map_or(0, |h| name_hash_v1_continue(h, b"/"));
            tree_entries(self.hash, id, data, |oid, k, name| {
                out.push((
                    oid,
                    k == ObjectKind::Tree,
                    name_hash_v1_continue(prefix, name),
                ));
            })?;
        }
        Ok(out)
    }
}

/// Reads the objects of the pack a bitmap is written for from that pack
/// directly (every object the walks reach is in it), else from `source`.
/// The two walks of [`write_bitmap`] run at the same time: each gets a
/// delta base cache of its own.
struct PackFirst<'a, S: ?Sized> {
    pack: &'a crate::Pack,
    source: &'a S,
    caches: [std::sync::Mutex<crate::DeltaBaseCache>; 2],
}

impl<S: ObjectSource + ?Sized> ObjectSource for PackFirst<'_, S> {
    fn read(&self, id: &ObjectId) -> Result<Option<crate::Object>, crate::write::SourceError> {
        let mut cache = match self.caches[0].try_lock() {
            Ok(c) => c,
            Err(_) => self.caches[1].lock().unwrap_or_else(|e| e.into_inner()),
        };
        if let Ok(Some(o)) = self.pack.read(id, &mut cache) {
            return Ok(Some(o));
        }
        drop(cache);
        self.source.read(id)
    }

    fn kind(&self, id: &ObjectId) -> Result<Option<ObjectKind>, crate::write::SourceError> {
        self.source.kind(id)
    }

    fn header(
        &self,
        id: &ObjectId,
    ) -> Result<Option<(ObjectKind, u64)>, crate::write::SourceError> {
        self.source.header(id)
    }

    fn is_shallow(&self, id: &ObjectId) -> bool {
        self.source.is_shallow(id)
    }
}

/// A tree entry: id, whether it is a tree, name hash of its path.
type NamedEntry = (ObjectId, bool, u32);

/// Call `f` with the id, type and name of every entry of the tree `id`
/// (content `data`), in order; gitlinks are left out.
fn tree_entries(
    hash: HashKind,
    id: &ObjectId,
    data: &[u8],
    mut f: impl FnMut(ObjectId, ObjectKind, &[u8]),
) -> Result<(), BuildError> {
    for e in TreeIter::new(hash, data) {
        let e = e.map_err(|_| BuildError::Read(*id, "corrupt object".into()))?;
        match e.mode_bits & 0o170000 {
            0o160000 => {}
            0o040000 => f(e.oid, ObjectKind::Tree, e.name),
            _ => f(e.oid, ObjectKind::Blob, e.name),
        }
    }
    Ok(())
}

/// One selected commit and its bitmap.
pub struct Selected {
    /// The commit.
    pub id: ObjectId,
    /// Objects reachable from it.
    pub bitmap: std::sync::Arc<Bitmap>,
}

/// Maps the ids of the objects of a bitmap to their bits: an open
/// addressing table of 8 bytes a slot (the bit and four more bytes of
/// the id) over the object list, instead of a hash map holding every id.
pub struct BitTable<'o> {
    objects: &'o [(ObjectId, ObjectKind)],
    /// Bit + 1 (0: empty) and bytes 8..12 of the id.
    slots: Vec<(u32, u32)>,
    mask: usize,
}

impl<'o> BitTable<'o> {
    /// The table of `objects` (bit `n` is `objects[n]`; ids are unique).
    pub fn new(objects: &'o [(ObjectId, ObjectKind)]) -> BitTable<'o> {
        let size = (objects.len() * 2).next_power_of_two().max(16);
        let mut t = BitTable {
            objects,
            slots: vec![(0, 0); size],
            mask: size - 1,
        };
        for (bit, (id, _)) in objects.iter().enumerate() {
            let (mut i, tag) = t.start(id);
            while t.slots[i].0 != 0 {
                i = (i + 1) & t.mask;
            }
            t.slots[i] = (bit as u32 + 1, tag);
        }
        t
    }

    fn start(&self, id: &ObjectId) -> (usize, u32) {
        let b = id.as_bytes();
        let h = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        let tag = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
        (h as usize & self.mask, tag)
    }

    /// The bit of `id`, if it is one of the objects.
    pub fn get(&self, id: &ObjectId) -> Option<usize> {
        let (mut i, tag) = self.start(id);
        loop {
            let (b, t) = self.slots[i];
            if b == 0 {
                return None;
            }
            if t == tag && self.objects[b as usize - 1].0 == *id {
                return Some(b as usize - 1);
            }
            i = (i + 1) & self.mask;
        }
    }
}

/// The objects a commit, tree or tag refers to, as bits, for the walks of
/// [`build`]: each is read and looked up once, not once per bitmap, as
/// long as the lists fit into [`Children::BUDGET`].
struct Children {
    /// Per bit: where its list starts in `lists`; [`Children::NEW`]: not
    /// walked yet, [`Children::ONCE`]: walked once (a list is kept from
    /// the second time on: most trees are walked once only).
    at: Vec<u32>,
    /// Per list its length, then the bits.
    lists: Vec<u32>,
}

impl Children {
    /// At most this many `u32`s are kept (128 MiB; git.git needs about
    /// 80 MiB).
    const BUDGET: usize = 32 << 20;
    const NEW: u32 = u32::MAX;
    const ONCE: u32 = u32::MAX - 1;

    fn new(n: usize) -> Children {
        Children {
            at: vec![Self::NEW; n],
            lists: Vec::new(),
        }
    }

    /// Push the children of `bit` onto `stack`, in reverse (to be walked
    /// in order).
    fn push<S: ObjectSource + ?Sized>(
        &mut self,
        graph: &mut Graph<'_, S>,
        table: &BitTable<'_>,
        bit: usize,
        stack: &mut Vec<u32>,
    ) -> Result<(), BuildError> {
        let at = self.at[bit];
        if at < Self::ONCE {
            let at = at as usize;
            let len = self.lists[at] as usize;
            stack.extend(self.lists[at + 1..at + 1 + len].iter().rev());
            return Ok(());
        }
        let (id, kind) = table.objects[bit];
        let first = stack.len();
        let mut missing = None;
        let mut add = |oid: &ObjectId| match table.get(oid) {
            Some(b) => stack.push(b as u32),
            None => {
                missing.get_or_insert(*oid);
            }
        };
        match &*graph.node(&id, kind)? {
            Node::Commit { tree, parents, .. } => {
                add(tree);
                for p in parents.iter().rev() {
                    add(p);
                }
            }
            Node::Tree(data) => {
                tree_entries(graph.hash, &id, data, |oid, _, _| add(&oid))?;
                stack[first..].reverse();
            }
            Node::Tag(target) => add(target),
            Node::Blob => {}
        }
        if let Some(id) = missing {
            return Err(BuildError::Missing(id));
        }
        let len = stack.len() - first;
        if at == Self::NEW {
            self.at[bit] = Self::ONCE;
        } else if self.lists.len() + len < Self::BUDGET {
            self.at[bit] = self.lists.len() as u32;
            self.lists.push(len as u32);
            self.lists.extend(stack[first..].iter().rev());
        }
        Ok(())
    }
}

/// Compute the bitmaps of `selected`, in that order (the order they are
/// written in). `table` maps the ids of the pack (MIDX) to bits. A
/// bitmap has as many words as its last set bit needs.
pub fn build<S: ObjectSource + ?Sized>(
    graph: &mut Graph<'_, S>,
    selected: &[ObjectId],
    table: &BitTable<'_>,
) -> Result<Vec<Selected>, BuildError> {
    let n = table.objects.len();
    let mut done: Vec<Option<std::sync::Arc<Bitmap>>> = vec![None; n];
    let mut children = Children::new(n);
    let mut out = Vec::with_capacity(selected.len());
    let mut stack: Vec<u32> = Vec::new();
    for c in selected {
        let mut bm = Bitmap::new();
        let start = table.get(c).ok_or(BuildError::Missing(*c))?;
        stack.push(start as u32);
        while let Some(bit) = stack.pop() {
            let bit = bit as usize;
            if bm.get(bit) {
                continue;
            }
            let kind = table.objects[bit].1;
            if kind == ObjectKind::Commit
                && let Some(b) = &done[bit]
            {
                bm.or(b);
                continue;
            }
            bm.set(bit);
            if kind != ObjectKind::Blob {
                children.push(graph, table, bit, &mut stack)?;
            }
        }
        bm.trim();
        let bm = std::sync::Arc::new(bm);
        done[start] = Some(bm.clone());
        out.push(Selected { id: *c, bitmap: bm });
    }
    Ok(out)
}

/// The bytes of a `.bitmap` file for the objects `objs` (types, index
/// positions, checksum), with the commit bitmaps `entries` (oldest first,
/// the order of [`build`]); `entry_pos` gives the index position of a
/// commit, `name_hashes` the name hashes by bit (written in index order
/// when the cache is on).
pub fn serialize(
    hash: HashKind,
    objs: &Objects<'_>,
    entries: &[Selected],
    entry_pos: &dyn Fn(&ObjectId) -> u32,
    name_hashes: &[u32],
    pseudo_merges: &[(Bitmap, Bitmap)],
    opts: Options,
) -> Vec<u8> {
    let index_pos = objs.index_pos;
    let checksum = objs.checksum;
    let n = objs.objects.len();
    let mut flags = FLAG_FULL_DAG;
    if opts.hash_cache {
        flags |= FLAG_HASH_CACHE;
    }
    if opts.lookup_table {
        flags |= FLAG_LOOKUP_TABLE;
    }
    if !pseudo_merges.is_empty() {
        flags |= FLAG_PSEUDO_MERGES;
    }
    let mut out = Vec::new();
    out.extend_from_slice(SIGNATURE);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    out.extend_from_slice(checksum);

    // Only the objects of this pack (layer) are typed here; those of the
    // layers below are in their own files.
    let mut types: [Bitmap; 4] = Default::default();
    for (bit, (_, k)) in objs.objects.iter().enumerate().skip(objs.base) {
        types[type_slot(*k)].set(bit);
    }
    for t in &types {
        t.encode_trimmed(&mut out);
    }

    // (entry start offset, xor row) per entry.
    let mut written: Vec<(usize, Option<usize>)> = Vec::with_capacity(entries.len());
    for (k, e) in entries.iter().enumerate() {
        let raw = e.bitmap.compressed_words();
        let mut best: Option<(usize, usize, Bitmap)> = None;
        for j in 1..=k.min(XOR_WINDOW) {
            let mut x = (*e.bitmap).clone();
            x.xor(&entries[k - j].bitmap);
            let size = x.compressed_words();
            if best.as_ref().is_none_or(|b| size < b.0) {
                best = Some((size, j, x));
            }
        }
        let start = out.len();
        out.extend_from_slice(&entry_pos(&e.id).to_be_bytes());
        match best {
            Some((size, j, x)) if size < raw => {
                out.push(j as u8);
                out.push(0);
                x.encode_full(&mut out);
                written.push((start, Some(k - j)));
            }
            _ => {
                out.push(0);
                out.push(0);
                e.bitmap.encode_full(&mut out);
                written.push((start, None));
            }
        }
    }

    if !pseudo_merges.is_empty() {
        let at = out.len();
        out.extend_from_slice(&pseudo::serialize(pseudo_merges, at));
    }

    if opts.lookup_table {
        let mut rows: Vec<usize> = (0..entries.len()).collect();
        rows.sort_by_key(|&i| entry_pos(&entries[i].id));
        let mut row_of = vec![0u32; entries.len()];
        for (r, &i) in rows.iter().enumerate() {
            row_of[i] = r as u32;
        }
        for &i in &rows {
            out.extend_from_slice(&entry_pos(&entries[i].id).to_be_bytes());
            out.extend_from_slice(&(written[i].0 as u64).to_be_bytes());
            let x = written[i].1.map_or(u32::MAX, |b| row_of[b]);
            out.extend_from_slice(&x.to_be_bytes());
        }
    }

    if opts.hash_cache {
        // By position within this pack (layer).
        let base = objs.base;
        let mut cache = vec![0u32; n - base];
        for bit in base..n {
            cache[index_pos[bit] as usize - base] = name_hashes.get(bit).copied().unwrap_or(0);
        }
        for h in cache {
            out.extend_from_slice(&h.to_be_bytes());
        }
    }

    let mut hasher = Hasher::new(hash);
    hasher.update(&out);
    if let Ok(sum) = hasher.finalize() {
        out.extend_from_slice(sum.as_bytes());
    }
    out
}

/// The objects a bitmap is written for.
pub struct Objects<'a> {
    /// Id and type of every object, by bit.
    pub objects: &'a [(ObjectId, ObjectKind)],
    /// Position in the `.idx` (MIDX) of every object, by bit.
    pub index_pos: &'a [u32],
    /// Checksum of the pack (MIDX).
    pub checksum: &'a [u8],
    /// Number of objects of the layers below an incremental MIDX layer
    /// (0 otherwise). They come first, at bits and positions `0..base`;
    /// commit bitmaps cover them, the type bitmaps and the name-hash cache
    /// only the objects from `base` on.
    pub base: usize,
}

/// Where the name hashes come from.
pub enum NameHashes {
    /// Walk the trees of the candidate commits.
    Walk,
    /// Given, by bit.
    Given(Vec<u32>),
}

/// What [`write_bitmap`] did.
#[derive(Debug, Default, Clone)]
pub struct Written {
    /// The file content.
    pub bytes: Vec<u8>,
    /// Number of selected commits.
    pub selected: usize,
    /// Number of maximal commits: the selected ones plus those whose
    /// first-parent children are reached by different selected commits.
    pub maximal: usize,
    /// Number of pseudo-merge bitmaps written.
    pub pseudo_merges: usize,
    /// Number of them with the commits of a pseudo-merge of the bitmap
    /// being replaced.
    pub pseudo_reused: usize,
}

/// Count the maximal commits of `selected`. Walking from the selected
/// commits towards the roots (children first), every commit carries the
/// set of selected commits that reach it along first-parent edges. A
/// commit is maximal when it is selected or when its first-parent
/// children carry different sets (observed with git 2.56: the second
/// parents of merges do not take part).
pub fn count_maximal<S: ObjectSource + ?Sized>(
    graph: &mut Graph<'_, S>,
    selected: &[ObjectId],
) -> Result<usize, BuildError> {
    // The commits reachable from the selected ones, with their parents.
    let mut parents: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    let mut stack: Vec<ObjectId> = selected.to_vec();
    while let Some(c) = stack.pop() {
        if parents.contains_key(&c) {
            continue;
        }
        let ps = graph.parents(&c)?;
        stack.extend(ps.iter().copied());
        parents.insert(c, ps);
    }
    let mut children_left: HashMap<ObjectId, usize> = parents.keys().map(|c| (*c, 0)).collect();
    for ps in parents.values() {
        for p in ps {
            *children_left.get_mut(p).expect("walked") += 1;
        }
    }
    let bit: HashMap<ObjectId, u32> = selected
        .iter()
        .enumerate()
        .map(|(i, c)| (*c, i as u32))
        .collect();
    // Interned sets of selected commits (sorted bit numbers).
    let mut sets = MaskSets::default();
    // The set arriving at a commit from its first-parent children, and
    // whether two of them differed.
    let mut incoming: HashMap<ObjectId, (usize, bool)> = HashMap::new();
    let mut ready: Vec<ObjectId> = children_left
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(c, _)| *c)
        .collect();
    ready.sort();
    let mut count = 0;
    while let Some(c) = ready.pop() {
        let got = incoming.remove(&c);
        let mut mask = got.map(|(m, _)| m);
        if let Some(&b) = bit.get(&c) {
            count += 1;
            let single = sets.intern(vec![b]);
            mask = Some(match mask {
                Some(m) => sets.union(m, single),
                None => single,
            });
        } else if got.is_some_and(|(_, differ)| differ) {
            count += 1;
        }
        let ps = &parents[&c];
        if let (Some(m), Some(fp)) = (mask, ps.first()) {
            match incoming.get(fp).copied() {
                None => {
                    incoming.insert(*fp, (m, false));
                }
                Some((old, _)) if old == m => {}
                Some((old, _)) => {
                    let u = sets.union(old, m);
                    incoming.insert(*fp, (u, true));
                }
            }
        }
        for p in ps {
            let n = children_left.get_mut(p).expect("walked");
            *n -= 1;
            if *n == 0 {
                ready.push(*p);
            }
        }
    }
    Ok(count)
}

/// Interned sets of selected commits for [`count_maximal`]: equal sets
/// get the same number.
#[derive(Default)]
struct MaskSets {
    sets: Vec<Vec<u32>>,
    ids: HashMap<Vec<u32>, usize>,
}

impl MaskSets {
    fn intern(&mut self, v: Vec<u32>) -> usize {
        if let Some(&i) = self.ids.get(&v) {
            return i;
        }
        self.sets.push(v.clone());
        self.ids.insert(v, self.sets.len() - 1);
        self.sets.len() - 1
    }

    fn union(&mut self, a: usize, b: usize) -> usize {
        if a == b {
            return a;
        }
        let mut v: Vec<u32> = self.sets[a].iter().chain(&self.sets[b]).copied().collect();
        v.sort_unstable();
        v.dedup();
        self.intern(v)
    }
}

/// Build a complete `.bitmap` file. `candidates` are the commits that may
/// be selected, in pack (walk) order; `preferred` tells the preferred
/// tips; `pseudo_input` the pseudo-merge groups.
#[allow(clippy::too_many_arguments)]
pub fn write_bitmap<S: ObjectSource + Sync + ?Sized>(
    source: &S,
    hash: HashKind,
    objs: &Objects<'_>,
    candidates: &[ObjectId],
    preferred: &dyn Fn(&ObjectId) -> bool,
    names: NameHashes,
    pseudo_input: &pseudo::Input,
    opts: Options,
) -> Result<Written, BuildError> {
    let n = objs.objects.len();
    let table = BitTable::new(objs.objects);
    let bit_of = |id: &ObjectId| table.get(id);
    let mut graph = Graph::new(source, hash);
    let mut dated = Vec::with_capacity(candidates.len());
    for c in candidates {
        let merge = graph.parents(c)?.len() > 1;
        dated.push((*c, graph.commit_date(c)?, merge));
    }
    let mut picked = select_commits(&dated, preferred);
    // Written oldest first, sorted from the order of selection with the
    // C library's `qsort` again: equal dates stay in selection (pack)
    // order with glibc, macOS's quicksort reorders them.
    rgit_fs::qsort::system_qsort_by(&mut picked, |&a, &b| dated[a].1.cmp(&dated[b].1));
    let selected: Vec<ObjectId> = picked.iter().map(|&i| dated[i].0).collect();
    // The name hashes need a walk over all trees of their own: it runs
    // on another thread, beside the bitmaps.
    let walk_names = |names: NameHashes| -> Result<Vec<u32>, BuildError> {
        match names {
            NameHashes::Given(v) => Ok(v),
            NameHashes::Walk if opts.hash_cache => {
                let mut v = Graph::new(source, hash).name_hashes(candidates, n, &bit_of)?;
                name_tags(source, hash, objs.objects, &mut v);
                Ok(v)
            }
            NameHashes::Walk => Ok(Vec::new()),
        }
    };
    let (maximal, entries, hashes) = std::thread::scope(|s| {
        let names = s.spawn(move || walk_names(names));
        let bitmaps = (|| {
            let maximal = count_maximal(&mut graph, &selected)?;
            let entries = build(&mut graph, &selected, &table)?;
            Ok((maximal, entries))
        })();
        let hashes = names.join().expect("name hash thread");
        bitmaps.and_then(|(m, e)| Ok((m, e, hashes?)))
    })?;
    let selected_set: HashSet<ObjectId> = selected.iter().copied().collect();
    let groups = pseudo::group_commits(
        pseudo_input,
        &|id| bit_of(id).is_some(),
        &selected_set,
        &mut |id| graph.commit_date(id).unwrap_or(0),
    );
    let stored: HashMap<ObjectId, std::sync::Arc<Bitmap>> =
        entries.iter().map(|e| (e.id, e.bitmap.clone())).collect();
    let mut merges = Vec::with_capacity(groups.len());
    for commits in &groups {
        let mut cb = Bitmap::new();
        let mut starts = Vec::with_capacity(commits.len());
        for c in commits {
            if let Some(b) = bit_of(c) {
                cb.set(b);
            }
            starts.push((*c, ObjectKind::Commit));
        }
        let mut ob = Bitmap::new();
        graph.fill(
            &starts,
            &mut ob,
            &mut |id| stored.get(id).cloned(),
            &mut |id, _| bit_of(id),
        )?;
        cb.trim();
        ob.trim();
        merges.push((cb, ob));
    }
    let entry_pos = |id: &ObjectId| bit_of(id).map_or(0, |b| objs.index_pos[b]);
    let bytes = serialize(hash, objs, &entries, &entry_pos, &hashes, &merges, opts);
    Ok(Written {
        bytes,
        selected: selected.len(),
        maximal,
        pseudo_merges: merges.len(),
        pseudo_reused: pseudo::count_reused(&groups, &pseudo_input.previous),
    })
}

/// Name the annotated tags of `objects` by their `tag` header in `names`
/// (by bit).
fn name_tags<S: ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    objects: &[(ObjectId, ObjectKind)],
    names: &mut [u32],
) {
    for (bit, (id, kind)) in objects.iter().enumerate() {
        if *kind != ObjectKind::Tag {
            continue;
        }
        if let Ok(Some(obj)) = source.read(id)
            && let Ok(t) = Tag::parse(hash, &obj.data)
        {
            names[bit] = t.name().map_or(0, name_hash_v1);
        }
    }
}

/// [`write_bitmap`] for one pack: every commit of the pack is a
/// candidate. `walk_order` is the order the commits were found in when
/// the pack was built (git's revision walk order); without it, pack order
/// is used. `names` gives the name hashes of the objects found in the
/// trees of the commits (as a walk over them in `walk_order` finds them,
/// see the [module](self) docs; objects not given get 0, annotated tags
/// their tag name); without it the trees are walked here.
pub fn write_pack_bitmap<S: ObjectSource + Sync + ?Sized>(
    pack: &crate::Pack,
    source: &S,
    walk_order: Option<&[ObjectId]>,
    names: Option<&mut dyn Iterator<Item = (ObjectId, u32)>>,
    preferred: &dyn Fn(&ObjectId) -> bool,
    pseudo_input: &pseudo::Input,
    opts: Options,
) -> Result<Written, BuildError> {
    let idx = pack.index();
    let hash = idx.hash_kind();
    let mut by_offset: Vec<(u64, u32)> = Vec::with_capacity(idx.len() as usize);
    for p in 0..idx.len() {
        let off = idx
            .offset_at(p)
            .map_err(|e| BuildError::Read(idx.id_at(p), e.to_string()))?;
        by_offset.push((off, p));
    }
    by_offset.sort_unstable();
    let mut objects: Vec<(ObjectId, ObjectKind)> = Vec::with_capacity(by_offset.len());
    let mut index_pos = Vec::with_capacity(by_offset.len());
    let mut commits: Vec<ObjectId> = Vec::new();
    // The type of an `OFS_DELTA` is that of its base, which comes earlier
    // in the pack: known already when going by offset (`objects` is in
    // offset order).
    for &(off, p) in &by_offset {
        let id = idx.id_at(p);
        let header = pack.data().and_then(|d| d.entry_header(off)).ok();
        let known = match header.map(|h| h.kind) {
            Some(crate::data::EntryKind::Base(k)) => Some(k),
            Some(crate::data::EntryKind::OfsDelta { base_offset }) => by_offset[..objects.len()]
                .binary_search_by_key(&base_offset, |&(o, _)| o)
                .ok()
                .map(|i| objects[i].1),
            _ => None,
        };
        let kind = match known {
            Some(k) => k,
            None => {
                pack.object_info(off)
                    .map_err(|e| BuildError::Read(id, e.to_string()))?
                    .0
            }
        };
        if kind == ObjectKind::Commit {
            commits.push(id);
        }
        objects.push((id, kind));
        index_pos.push(p);
    }
    if let Some(order) = walk_order {
        let in_pack: HashSet<ObjectId> = commits.iter().copied().collect();
        let mut listed: HashSet<ObjectId> = HashSet::new();
        let mut ordered: Vec<ObjectId> = order
            .iter()
            .filter(|c| in_pack.contains(c) && listed.insert(**c))
            .copied()
            .collect();
        ordered.extend(commits.iter().filter(|c| !listed.contains(c)));
        commits = ordered;
    }
    let objs = Objects {
        objects: &objects,
        index_pos: &index_pos,
        checksum: idx.pack_checksum(),
        base: 0,
    };
    let source = PackFirst {
        pack,
        source,
        caches: [(); 2].map(|_| std::sync::Mutex::new(crate::DeltaBaseCache::new(32 << 20))),
    };
    let names = match names {
        Some(given) if opts.hash_cache => {
            let mut by_pos = vec![0u32; objects.len()];
            for (id, h) in given {
                if let Some(p) = idx.lookup(&id) {
                    by_pos[p as usize] = h;
                }
            }
            let mut v: Vec<u32> = index_pos.iter().map(|&p| by_pos[p as usize]).collect();
            name_tags(&source, hash, &objects, &mut v);
            NameHashes::Given(v)
        }
        Some(_) => NameHashes::Given(Vec::new()),
        None => NameHashes::Walk,
    };
    write_bitmap(
        &source,
        hash,
        &objs,
        &commits,
        preferred,
        names,
        pseudo_input,
        opts,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_hash_v1_continues() {
        let full = b"some dir/sub/a longer file name.txt";
        let mut h = name_hash_v1_continue(0, b"some dir");
        h = name_hash_v1_continue(h, b"/");
        h = name_hash_v1_continue(h, b"sub/a longer file name.txt");
        assert_eq!(h, name_hash_v1(full));
    }

    #[test]
    fn windows() {
        let ids: Vec<(ObjectId, i64, bool)> = (0..1000)
            .map(|i| (ObjectId::null(HashKind::Sha1), 1000 - i as i64, false))
            .collect();
        let sel = select_commits(&ids, &|_| false);
        assert_eq!(&sel[..3], &[0, 1, 2]);
        let tail: Vec<usize> = sel[100..].to_vec();
        assert_eq!(
            tail,
            [
                100, 102, 106, 114, 130, 162, 226, 327, 428, 529, 630, 731, 832, 933
            ]
        );
    }

    #[test]
    fn far_windows() {
        let ids: Vec<(ObjectId, i64, bool)> = (0..40000)
            .map(|i| (ObjectId::null(HashKind::Sha1), -(i as i64), false))
            .collect();
        let sel = select_commits(&ids, &|_| false);
        let pos = sel.iter().position(|&s| s == 20123).unwrap();
        assert_eq!(
            &sel[pos..],
            &[
                20123, 20248, 20498, 20998, 21998, 23998, 27998, 32999, 38000
            ]
        );
    }

    #[test]
    fn name_hash() {
        assert_eq!(name_hash_v1(b""), 0);
        assert_eq!(name_hash_v1(b"a"), u32::from(b'a') << 24);
        assert_eq!(name_hash_v1(b"a b"), name_hash_v1(b"ab"));
    }
}
