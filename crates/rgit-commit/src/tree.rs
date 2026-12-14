// SPDX-License-Identifier: MIT
//! Tree objects from an index (Documentation/git-write-tree.adoc).

use rgit_hash::ObjectId;
use rgit_index::{CacheTree, Index, TreeNode};
use rgit_object::{EntryMode, ObjectKind, Tree, TreeEntry};
use rgit_odb::ObjectDatabase;

/// Options of [`write_tree`].
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteTreeOptions<'a> {
    /// Do not check that the blobs the index names exist (`--missing-ok`).
    pub missing_ok: bool,
    /// Write only the tree of this directory (`--prefix=<dir>/`).
    pub prefix: Option<&'a str>,
}

/// Why no tree was written.
#[derive(Debug)]
pub enum WriteTreeError {
    /// The index has conflict entries; the paths in index order, each once.
    Unmerged(Vec<Vec<u8>>),
    /// An entry is also the leading directory of other entries (a corrupt
    /// index); each such entry once, with the first path below it.
    DirectoryFile(Vec<(Vec<u8>, Vec<u8>)>),
    /// An entry names an object that does not exist.
    MissingObject {
        mode: u32,
        id: ObjectId,
        path: Vec<u8>,
    },
    /// No entry lies below the prefix.
    PrefixNotFound(String),
    /// An entry has a mode trees cannot hold.
    BadMode,
    /// Writing an object failed.
    Odb(rgit_odb::Error),
}

impl std::fmt::Display for WriteTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteTreeError::Odb(e) => e.fmt(f),
            other => write!(f, "{other:?}"),
        }
    }
}

impl std::error::Error for WriteTreeError {}

type Item<'a> = (&'a [u8], u32, ObjectId);

/// Reports an index entry whose object does not exist.
type MissingCheck<'a> = &'a dyn Fn(&Item<'_>) -> Option<WriteTreeError>;

/// Write the trees for `index` (or its `prefix` subdirectory) and return
/// the top tree's id. Intent-to-add entries are left out; gitlinks are not
/// checked for existence.
pub fn write_tree(
    odb: &ObjectDatabase,
    index: &Index,
    opts: &WriteTreeOptions<'_>,
) -> Result<ObjectId, WriteTreeError> {
    write_tree_cached(odb, index, opts).map(|(id, _)| id)
}

/// [`write_tree`], also returning the cache tree (`TREE` extension) that
/// describes the written trees. There is none for a `prefix` or when the
/// index has intent-to-add entries (their directories have no valid tree).
pub fn write_tree_cached(
    odb: &ObjectDatabase,
    index: &Index,
    opts: &WriteTreeOptions<'_>,
) -> Result<(ObjectId, Option<CacheTree>), WriteTreeError> {
    let has_ita = index.entries().iter().any(|e| e.flags.intent_to_add);
    let mut items: Vec<Item<'_>> = Vec::new();
    let mut unmerged: Vec<Vec<u8>> = Vec::new();
    for e in index.entries() {
        if e.stage().get() != 0 {
            if unmerged.last().map(Vec::as_slice) != Some(e.path()) {
                unmerged.push(e.path().to_vec());
            }
            continue;
        }
        if e.flags.intent_to_add {
            continue;
        }
        items.push((e.path(), e.mode.0, e.id));
    }
    if !unmerged.is_empty() {
        return Err(WriteTreeError::Unmerged(unmerged));
    }
    let conflicts = directory_file_conflicts(index);
    if !conflicts.is_empty() {
        return Err(WriteTreeError::DirectoryFile(conflicts));
    }
    // A null object id is never valid, not even for a gitlink.
    if let Some((path, mode, id)) = items.iter().find(|it| it.2.is_null()) {
        return Err(WriteTreeError::MissingObject {
            mode: *mode,
            id: *id,
            path: path.to_vec(),
        });
    }
    // Whether an object the index names exists: the pack indexes and the
    // loose objects answer that without reading it; only then is the
    // header looked up (which may fetch it from a promisor remote).
    let exists = |id: &ObjectId| odb.contains(id) || matches!(odb.header(id), Ok(Some(_)));
    let missing = |item: &Item<'_>| -> Option<WriteTreeError> {
        let (path, mode, id) = *item;
        (mode & 0o170000 != 0o160000 && !exists(&id)).then(|| WriteTreeError::MissingObject {
            mode,
            id,
            path: path.to_vec(),
        })
    };
    if let Some(p) = opts.prefix {
        if !opts.missing_ok {
            if let Some(e) = items.iter().find_map(&missing) {
                return Err(e);
            }
        }
        let dir = p.trim_end_matches('/');
        if !dir.is_empty() {
            let want = format!("{dir}/");
            let sub: Vec<Item<'_>> = items
                .iter()
                .filter(|it| it.0.starts_with(want.as_bytes()))
                .copied()
                .collect();
            if sub.is_empty() {
                return Err(WriteTreeError::PrefixNotFound(p.to_owned()));
            }
            let b = Builder {
                odb,
                check: None,
                exists: &exists,
                present: Vec::new(),
            };
            return b
                .build(&sub, want.len(), b"", None, 0)
                .map(|(id, _)| (id, None));
        }
    }
    // The valid parts of the index's cache tree stand for the trees below
    // them, as in git: those are neither checked nor written again.
    let cached = if has_ita {
        None
    } else {
        index.cache_tree().map(|c| &c.root)
    };
    let check = (!opts.missing_ok && opts.prefix.is_none()).then_some(&missing as MissingCheck<'_>);
    let present = if check.is_some() {
        let mut wanted = Vec::new();
        plan(&items, 0, cached, 0, &mut wanted);
        prefetch(odb, &items, &wanted)
    } else {
        Vec::new()
    };
    let b = Builder {
        odb,
        check,
        exists: &exists,
        present,
    };
    let (id, root) = b.build(&items, 0, b"", cached, 0)?;
    Ok((id, (!has_ita).then_some(CacheTree { root })))
}

/// Entries of `index` whose path is also the leading directory of another
/// entry, each paired with the first such path. The other paths need not
/// follow directly: `docs-internal/x` sorts between `docs` and `docs/x`.
fn directory_file_conflicts(index: &Index) -> Vec<(Vec<u8>, Vec<u8>)> {
    let entries = index.entries();
    let mut out = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        // Every path sorting between `e` and `e/...` starts with `e`: when
        // the next entry does not, nothing lies below `e`.
        if !entries
            .get(i + 1)
            .is_some_and(|n| n.path().starts_with(e.path()))
        {
            continue;
        }
        let mut dir = e.path().to_vec();
        dir.push(b'/');
        let rest = &entries[i + 1..];
        let at = rest.partition_point(|o| o.path() < dir.as_slice());
        if let Some(o) = rest.get(at) {
            if o.path().starts_with(&dir) {
                out.push((e.path().to_vec(), o.path().to_vec()));
            }
        }
    }
    out
}

/// Positions (in `items`) of the entries [`Builder::build`] checks for
/// existence: those outside the valid parts of the cache tree `cached`.
/// A valid node counts as reusable here; should its tree be missing, the
/// build checks the entries below it one by one.
fn plan(
    items: &[Item<'_>],
    strip: usize,
    cached: Option<&TreeNode>,
    at: usize,
    out: &mut Vec<usize>,
) {
    if let Some(node) = cached {
        if node.id().is_some() && node.entry_count().map(|c| c as usize) == Some(items.len()) {
            return;
        }
    }
    let mut i = 0;
    while i < items.len() {
        let rest = &items[i].0[strip..];
        match rest.iter().position(|&c| c == b'/') {
            Some(slash) if !(slash + 1 == rest.len() && items[i].1 & 0o170000 == 0o040000) => {
                let name = &rest[..=slash];
                let mut j = i + 1;
                while j < items.len() && items[j].0[strip..].starts_with(name) {
                    j += 1;
                }
                let sub = cached.and_then(|n| n.child(&rest[..slash]));
                plan(&items[i..j], strip + slash + 1, sub, at + i, out);
                i = j;
            }
            _ => {
                if items[i].1 & 0o170000 != 0o160000 {
                    out.push(at + i);
                }
                i += 1;
            }
        }
    }
}

/// Which of the `wanted` items (positions in `items`) are known to exist:
/// the pack indexes and loose objects are asked ahead of the build, on
/// several threads for a large index. Only presence is recorded; an
/// object not found is left to the build's own check (which reports it,
/// or fetches it from a promisor remote).
fn prefetch(odb: &ObjectDatabase, items: &[Item<'_>], wanted: &[usize]) -> Vec<bool> {
    // Below this many lookups threads do not pay off.
    const PER_THREAD: usize = 1024;
    let mut present = vec![false; items.len()];
    // (Asking for the number of CPUs reads files: only when it matters.)
    let wanted_threads = 8.min(wanted.len() / PER_THREAD);
    let threads = if wanted_threads > 1 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(wanted_threads)
    } else {
        1
    };
    if threads == 1 {
        for &p in wanted {
            present[p] = odb.contains(&items[p].2);
        }
        return present;
    }
    // Filled in place: memory first allocated on a thread costs that
    // thread pages of its own.
    let mut hits = vec![false; wanted.len()];
    let chunk = wanted.len().div_ceil(threads);
    std::thread::scope(|s| {
        for (part, out) in wanted.chunks(chunk).zip(hits.chunks_mut(chunk)) {
            s.spawn(move || {
                for (&p, hit) in part.iter().zip(out) {
                    *hit = odb.contains(&items[p].2);
                }
            });
        }
    });
    for (&p, hit) in wanted.iter().zip(hits) {
        present[p] = hit;
    }
    present
}

/// Writes trees for [`write_tree_cached`].
struct Builder<'a> {
    odb: &'a ObjectDatabase,
    /// Reports a blob (or sparse directory tree) that does not exist.
    check: Option<MissingCheck<'a>>,
    exists: &'a dyn Fn(&ObjectId) -> bool,
    /// Per position in the items of the whole build: known to exist
    /// ([`prefetch`]); empty when nothing was looked up ahead.
    present: Vec<bool>,
}

impl Builder<'_> {
    /// The valid node of `cached` that covers exactly `items`, when its
    /// tree exists.
    fn reusable<'c>(&self, cached: Option<&'c TreeNode>, items: usize) -> Option<&'c TreeNode> {
        let node = cached?;
        let id = node.id()?;
        (node.entry_count()? as usize == items && (self.exists)(id)).then_some(node)
    }

    /// Whether the object of the item at position `at` must be checked.
    fn unverified(&self, at: usize) -> bool {
        !self.present.get(at).copied().unwrap_or(false)
    }

    /// Build the tree for `items` (in index order), whose paths all share
    /// the first `strip` bytes; `cached` is the cache tree node of this
    /// directory, if any; `at` the position of `items[0]` in the whole build.
    fn build(
        &self,
        items: &[Item<'_>],
        strip: usize,
        name: &[u8],
        cached: Option<&TreeNode>,
        at: usize,
    ) -> Result<(ObjectId, TreeNode), WriteTreeError> {
        if let Some(node) = self.reusable(cached, items.len()) {
            let mut node = node.clone();
            node.name = name.to_vec();
            return Ok((*node.id().expect("valid node"), node));
        }
        let mut tree = Tree::new();
        let mut children = Vec::new();
        let mut i = 0;
        while i < items.len() {
            let rest = &items[i].0[strip..];
            match rest.iter().position(|&c| c == b'/') {
                None => {
                    if let Some(e) = self
                        .check
                        .filter(|_| self.unverified(at + i))
                        .and_then(|c| c(&items[i]))
                    {
                        return Err(e);
                    }
                    let mode = EntryMode::from_bits(items[i].1);
                    tree.entries.push(TreeEntry::new(mode, rest, items[i].2));
                    i += 1;
                }
                // A sparse directory entry (gitformat-index(5)): the tree as
                // it is, a cache tree leaf covering this one entry.
                Some(slash) if slash + 1 == rest.len() && items[i].1 & 0o170000 == 0o040000 => {
                    if let Some(e) = self
                        .check
                        .filter(|_| self.unverified(at + i))
                        .and_then(|c| c(&items[i]))
                    {
                        return Err(e);
                    }
                    let dir = &rest[..slash];
                    let mode = EntryMode::from_bits(0o40000);
                    tree.entries.push(TreeEntry::new(mode, dir, items[i].2));
                    children.push(TreeNode::new_valid(dir.to_vec(), 1, items[i].2));
                    i += 1;
                }
                Some(slash) => {
                    let name = &rest[..=slash];
                    let mut j = i + 1;
                    while j < items.len() && items[j].0[strip..].starts_with(name) {
                        j += 1;
                    }
                    let dir = &rest[..slash];
                    let sub = cached.and_then(|n| n.child(dir));
                    let (oid, node) =
                        self.build(&items[i..j], strip + slash + 1, dir, sub, at + i)?;
                    children.push(node);
                    let mode = EntryMode::from_bits(0o40000);
                    tree.entries.push(TreeEntry::new(mode, dir, oid));
                    i = j;
                }
            }
        }
        tree.entries.sort_by(TreeEntry::cmp_tree_order);
        let id = self
            .odb
            .write(ObjectKind::Tree, &tree.serialize())
            .map_err(WriteTreeError::Odb)?;
        // Subtrees are kept ordered by name length, then name.
        children.sort_by(|a, b| a.name.len().cmp(&b.name.len()).then(a.name.cmp(&b.name)));
        let count = u32::try_from(items.len()).unwrap_or(u32::MAX);
        let mut node = TreeNode::new_valid(name.to_vec(), count, id);
        node.children = children;
        Ok((id, node))
    }
}
