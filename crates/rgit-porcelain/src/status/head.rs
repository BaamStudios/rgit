// SPDX-License-Identifier: MIT
//! `HEAD` against the index: the paths whose entries differ.

use std::collections::BTreeMap;

use rgit_hash::{HashKind, ObjectId};
use rgit_index::{Entry, Index, TreeNode};
use rgit_object::{EntryMode, TreeIter};

/// A `HEAD` entry: mode and id; `None` when `HEAD` does not have the path.
pub type HeadEntry = Option<(u32, ObjectId)>;

/// The result of [`head_changes`]: paths with their `HEAD` side, sorted.
pub type HeadChanges = Vec<(Vec<u8>, HeadEntry)>;

/// A tree of `HEAD` could not be read or parsed (git: "could not read
/// '`<id>`'").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreadableTree(pub ObjectId);

/// The entries of a tree, checked to parse.
fn entries<D: AsRef<[u8]>>(
    hash: HashKind,
    read_tree: &mut impl FnMut(&ObjectId) -> Option<D>,
    tree: &ObjectId,
) -> Result<D, UnreadableTree> {
    let data = read_tree(tree).ok_or(UnreadableTree(*tree))?;
    if TreeIter::new(hash, data.as_ref()).any(|e| e.is_err()) {
        return Err(UnreadableTree(*tree));
    }
    Ok(data)
}

/// The paths whose `HEAD` entry and index entry differ (staged changes,
/// conflicts, intent-to-add entries), sorted by path, with the `HEAD` side.
///
/// `read_tree(id)` returns the content of tree `id` (`None` when it cannot
/// be read). Like git, a subtree is not read at all when the cache tree
/// (`TREE` extension) of the index records it as `HEAD` has it, nor when
/// a sparse directory entry of the index names it.
///
/// `Ok(None)` when a tree has a name twice: then use
/// [`head_changes_flat`] with a fully expanded index.
///
/// # Errors
/// [`UnreadableTree`] when a tree cannot be read or parsed.
pub fn head_changes<D: AsRef<[u8]>>(
    hash: HashKind,
    read_tree: &mut impl FnMut(&ObjectId) -> Option<D>,
    tree: &ObjectId,
    index: &Index,
) -> Result<Option<HeadChanges>, UnreadableTree> {
    // The cache tree leaves out conflicts and intent-to-add entries; with
    // those every tree is read.
    let exact = index
        .entries()
        .iter()
        .any(|e| e.stage().is_conflict() || e.flags.intent_to_add);
    let node = if exact {
        None
    } else {
        index.cache_tree().map(|t| &t.root)
    };
    let mut out = Vec::new();
    let mut walk = HeadWalk {
        hash,
        read_tree,
        out: &mut out,
    };
    if walk.walk(tree, b"", index.entries(), node)? {
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(Some(out))
    } else {
        Ok(None)
    }
}

/// [`head_changes`] for a `HEAD` tree with duplicate names: like a map
/// from path to entry, the last entry for a path counts. `index` must not
/// be sparse.
///
/// # Errors
/// [`UnreadableTree`] when a tree cannot be read or parsed.
pub fn head_changes_flat<D: AsRef<[u8]>>(
    hash: HashKind,
    read_tree: &mut impl FnMut(&ObjectId) -> Option<D>,
    tree: &ObjectId,
    index: &Index,
) -> Result<HeadChanges, UnreadableTree> {
    let mut head = BTreeMap::new();
    collect_tree(hash, read_tree, tree, &mut Vec::new(), &mut head)?;
    let entries = index.entries();
    let mut out = Vec::new();
    for (path, &(mode, id)) in &head {
        let same = match &entries[index.path_range(path)] {
            [x] => {
                !x.stage().is_conflict() && !x.flags.intent_to_add && x.mode.0 == mode && x.id == id
            }
            _ => false,
        };
        if !same {
            out.push((path.clone(), Some((mode, id))));
        }
    }
    let mut last: Option<&[u8]> = None;
    for e in entries {
        if last != Some(e.path()) && !head.contains_key(e.path()) {
            out.push((e.path().to_vec(), None));
        }
        last = Some(e.path());
    }
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Every blob and gitlink of `tree` below `base` (empty or ending in `/`),
/// by path; for duplicate names the last entry counts.
fn collect_tree<D: AsRef<[u8]>>(
    hash: HashKind,
    read_tree: &mut impl FnMut(&ObjectId) -> Option<D>,
    tree: &ObjectId,
    base: &mut Vec<u8>,
    out: &mut BTreeMap<Vec<u8>, (u32, ObjectId)>,
) -> Result<(), UnreadableTree> {
    let data = entries(hash, read_tree, tree)?;
    for e in TreeIter::new(hash, data.as_ref()).flatten() {
        let len = base.len();
        base.extend_from_slice(e.name);
        let mode = EntryMode::from_bits(e.mode_bits).canonical();
        if mode.is_tree() {
            base.push(b'/');
            collect_tree(hash, read_tree, &e.oid, base, out)?;
        } else {
            out.insert(base.clone(), (mode.bits(), e.oid));
        }
        base.truncate(len);
    }
    Ok(())
}

struct HeadWalk<'a, F> {
    hash: HashKind,
    read_tree: &'a mut F,
    out: &'a mut Vec<(Vec<u8>, HeadEntry)>,
}

impl<D: AsRef<[u8]>, F: FnMut(&ObjectId) -> Option<D>> HeadWalk<'_, F> {
    /// The walk for `tree` at `prefix` (empty or ending in `/`); `entries`
    /// are the index entries below `prefix`, `node` the cache tree node of
    /// the directory. `false` when a tree has a name twice (then the
    /// result is incomplete).
    fn walk(
        &mut self,
        tree: &ObjectId,
        prefix: &[u8],
        entries: &[Entry],
        node: Option<&TreeNode>,
    ) -> Result<bool, UnreadableTree> {
        if let Some(n) = node {
            let count = n.entry_count().and_then(|c| usize::try_from(c).ok());
            if n.id() == Some(tree) && count == Some(entries.len()) {
                return Ok(true);
            }
        }
        // A sparse directory entry holding this tree (the caller expanded
        // those holding another one).
        if let [e] = entries
            && e.mode.is_dir()
            && e.path() == prefix
            && e.id == *tree
        {
            return Ok(true);
        }
        let data = entries_checked(self.hash, self.read_tree, tree)?;
        let Some(data) = data else {
            return Ok(false);
        };
        // Index entries that HEAD has at their path or below a directory.
        let mut covered = vec![false; entries.len()];
        let mut path = prefix.to_vec();
        for e in TreeIter::new(self.hash, data.as_ref()).flatten() {
            path.truncate(prefix.len());
            path.extend_from_slice(e.name);
            let mode = EntryMode::from_bits(e.mode_bits).canonical();
            if mode.is_tree() {
                path.push(b'/');
                let start = entries.partition_point(|x| x.path() < path.as_slice());
                let len = entries[start..].partition_point(|x| x.path().starts_with(&path));
                covered[start..start + len].fill(true);
                let child = node.and_then(|n| n.child(e.name));
                if !self.walk(&e.oid, &path, &entries[start..start + len], child)? {
                    return Ok(false);
                }
                continue;
            }
            let start = entries.partition_point(|x| x.path() < path.as_slice());
            let len = entries[start..].partition_point(|x| x.path() == path.as_slice());
            covered[start..start + len].fill(true);
            let head = (mode.bits(), e.oid);
            let same = match &entries[start..start + len] {
                [x] => {
                    !x.stage().is_conflict()
                        && !x.flags.intent_to_add
                        && x.mode.0 == head.0
                        && x.id == head.1
                }
                _ => false,
            };
            if !same {
                self.out.push((path.clone(), Some(head)));
            }
        }
        // Index paths HEAD does not have.
        let mut last: Option<&[u8]> = None;
        for (e, covered) in entries.iter().zip(covered) {
            if !covered && last != Some(e.path()) {
                self.out.push((e.path().to_vec(), None));
                last = Some(e.path());
            }
        }
        Ok(true)
    }
}

/// The content of `tree`, checked to parse; `None` when it has a name
/// twice.
fn entries_checked<D: AsRef<[u8]>>(
    hash: HashKind,
    read_tree: &mut impl FnMut(&ObjectId) -> Option<D>,
    tree: &ObjectId,
) -> Result<Option<D>, UnreadableTree> {
    let data = entries(hash, read_tree, tree)?;
    let mut names: Vec<&[u8]> = TreeIter::new(hash, data.as_ref())
        .flatten()
        .map(|e| e.name)
        .collect();
    names.sort_unstable();
    if names.windows(2).any(|w| w[0] == w[1]) {
        return Ok(None);
    }
    drop(names);
    Ok(Some(data))
}
