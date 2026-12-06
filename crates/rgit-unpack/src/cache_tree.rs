// SPDX-License-Identifier: MIT

//! Rebuilding the cache tree of an unpacked index.
//!
//! After a merge git records a cache tree node for every directory of the
//! index and marks it valid only when the tree object it would produce
//! already exists in the repository (so a directory taken over unchanged
//! from a tree is valid, a directory with carried-over local changes is
//! not). Observed with `git read-tree -m` and checked by the differential
//! tests.

use rgit_hash::{HashKind, ObjectId, hash_object};
use rgit_index::{CacheTree, Entry, Index, TreeNode};

use crate::objects::Objects;

/// The cache tree for `index`: one node per directory, valid where the
/// tree object exists in `odb`.
pub fn repair_cache_tree(index: &Index, odb: &dyn Objects) -> CacheTree {
    repair_cache_tree_reusing(index, odb, &|_, _| None)
}

/// [`repair_cache_tree`], taking the node `reuse` gives for a directory
/// (path without trailing slash, and the entries below it) instead of
/// building it.
pub fn repair_cache_tree_reusing(index: &Index, odb: &dyn Objects, reuse: Reuse<'_>) -> CacheTree {
    let entries = index.entries();
    let (root, _) = build(entries, 0, b"", odb.hash_kind(), odb, reuse);
    CacheTree { root }
}

/// A node to take over for a directory, see [`repair_cache_tree_reusing`].
pub type Reuse<'a> = &'a dyn Fn(&[u8], &[Entry]) -> Option<TreeNode>;

/// `old` again for `entries` (all below its directory, whose path prefix
/// is `strip` bytes long) when it and the nodes below it are valid and
/// cover just as many entries, with a node for every subdirectory; the
/// entries must be the ones `old` was made for.
pub fn reuse_node(old: &TreeNode, entries: &[Entry], strip: usize) -> Option<TreeNode> {
    if old.entry_count()? as usize != entries.len() {
        return None;
    }
    let mut node = TreeNode::new_valid(old.name.clone(), old.entry_count()?, *old.id()?);
    let mut i = 0;
    while i < entries.len() {
        let rest = &entries[i].path()[strip..];
        let Some(slash) = rest.iter().position(|&b| b == b'/') else {
            i += 1;
            continue;
        };
        let dir = &rest[..=slash];
        let mut j = i + 1;
        while j < entries.len() && entries[j].path()[strip..].starts_with(dir) {
            j += 1;
        }
        let child = old.child(&rest[..slash])?;
        node.children
            .push(reuse_node(child, &entries[i..j], strip + slash + 1)?);
        i = j;
    }
    node.children
        .sort_by(|a, b| a.name.len().cmp(&b.name.len()).then(a.name.cmp(&b.name)));
    Some(node)
}

/// Builds the node for the entries (all below the same directory, whose
/// path prefix is `strip` bytes long) and returns its tree id when it can
/// be computed.
fn build(
    entries: &[Entry],
    strip: usize,
    name: &[u8],
    kind: HashKind,
    odb: &dyn Objects,
    reuse: Reuse<'_>,
) -> (TreeNode, Option<ObjectId>) {
    let mut children = Vec::new();
    // (name, is_tree, mode digits, id)
    let mut items: Vec<(Vec<u8>, bool, String, ObjectId)> = Vec::new();
    let mut computable = true;
    let mut i = 0;
    while i < entries.len() {
        let rest = &entries[i].path()[strip..];
        match rest.iter().position(|&b| b == b'/') {
            None => {
                let e = &entries[i];
                if e.stage().is_conflict() || e.flags.intent_to_add {
                    computable = false;
                } else {
                    items.push((rest.to_vec(), false, format!("{:o}", e.mode.0), e.id));
                }
                i += 1;
            }
            // A sparse directory entry: its tree, a leaf covering it.
            Some(slash) if slash + 1 == rest.len() && entries[i].mode.is_dir() => {
                let e = &entries[i];
                let name = &rest[..slash];
                children.push(TreeNode::new_valid(name.to_vec(), 1, e.id));
                items.push((name.to_vec(), true, "40000".into(), e.id));
                i += 1;
            }
            Some(slash) => {
                let dir = &rest[..=slash];
                let mut j = i + 1;
                while j < entries.len() && entries[j].path()[strip..].starts_with(dir) {
                    j += 1;
                }
                let full = &entries[i].path()[..strip + slash];
                let (node, id) = match reuse(full, &entries[i..j]) {
                    Some(mut node) => {
                        node.name = rest[..slash].to_vec();
                        let id = node.id().copied();
                        (node, id)
                    }
                    None => build(
                        &entries[i..j],
                        strip + slash + 1,
                        &rest[..slash],
                        kind,
                        odb,
                        reuse,
                    ),
                };
                children.push(node);
                match id {
                    Some(id) => items.push((rest[..slash].to_vec(), true, "40000".into(), id)),
                    None => computable = false,
                }
                i = j;
            }
        }
    }
    children.sort_by(|a, b| a.name.len().cmp(&b.name.len()).then(a.name.cmp(&b.name)));
    let id = if computable {
        items.sort_by(|a, b| rgit_object::entry_cmp(&a.0, a.1, &b.0, b.1));
        let mut data = Vec::new();
        for (n, _, mode, id) in &items {
            data.extend_from_slice(mode.as_bytes());
            data.push(b' ');
            data.extend_from_slice(n);
            data.push(0);
            data.extend_from_slice(id.as_bytes());
        }
        hash_object(kind, "tree", &data).ok()
    } else {
        None
    };
    let mut node = match id {
        Some(id) if odb.has(&id) => TreeNode::new_valid(
            name.to_vec(),
            u32::try_from(entries.len()).unwrap_or(u32::MAX),
            id,
        ),
        _ => TreeNode::new_invalid(name.to_vec()),
    };
    node.children = children;
    (node, id)
}
