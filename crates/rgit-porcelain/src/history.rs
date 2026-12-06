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

use std::collections::HashMap;

use rgit_hash::ObjectId;
use rgit_object::{Commit, ObjectKind, Tag, TreeIter};
use rgit_pathspec::{DirInterest, Pathspec};
use rgit_revwalk::revision::ObjectLookup;
use rgit_revwalk::walk::{CommitInfo, CommitSource};

/// One tree entry, its name borrowed from the tree's data.
struct Item<'d> {
    name: &'d [u8],
    mode: u32,
    id: ObjectId,
}

impl Item<'_> {
    fn is_tree(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }
}

/// The data of `tree` (empty for `None`).
///
/// # Errors
/// The id of a tree that cannot be read.
fn read_tree<O: ObjectLookup + ?Sized>(
    objects: &O,
    tree: Option<&ObjectId>,
) -> Result<Vec<u8>, ObjectId> {
    let Some(tree) = tree else {
        return Ok(Vec::new());
    };
    let (kind, data) = objects.read(tree).ok().flatten().ok_or(*tree)?;
    if kind != ObjectKind::Tree {
        return Err(*tree);
    }
    Ok(data)
}

/// The entries of the tree `data` read by [`read_tree`] for `tree`.
///
/// # Errors
/// `tree` when the data cannot be parsed.
fn items<'d, O: ObjectLookup + ?Sized>(
    objects: &O,
    tree: Option<&ObjectId>,
    data: &'d [u8],
) -> Result<Vec<Item<'d>>, ObjectId> {
    let Some(tree) = tree else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in TreeIter::new(objects.hash_kind(), data) {
        let entry = entry.map_err(|_| *tree)?;
        out.push(Item {
            name: entry.name,
            mode: entry.mode_bits,
            id: entry.oid,
        });
    }
    Ok(out)
}

/// Whether no two entries of `items` have the same name, for entries in
/// the order git sorts them (a directory as if its name ended in `/`).
/// Out of that order the answer is `false`.
fn distinct_names(items: &[Item<'_>]) -> bool {
    let key = |i: &Item<'_>, at: usize| match i.name.get(at) {
        Some(&b) => Some(b),
        None if at == i.name.len() && i.is_tree() => Some(b'/'),
        None => None,
    };
    let tree_order = |a: &Item<'_>, b: &Item<'_>| {
        let mut at = 0;
        loop {
            match (key(a, at), key(b, at)) {
                (Some(x), Some(y)) if x == y => at += 1,
                (x, y) => return x.cmp(&y),
            }
        }
    };
    items.iter().enumerate().all(|(n, item)| {
        if n > 0 && tree_order(&items[n - 1], item) != std::cmp::Ordering::Less {
            return false;
        }
        // A file of the same name sorts before a directory, with only
        // names that extend it in between.
        !item.is_tree()
            || items[..n]
                .iter()
                .rev()
                .take_while(|p| p.name.starts_with(item.name))
                .all(|p| p.name != item.name)
    })
}

/// Whether some path of `pathspec` differs between the trees `a` and `b`
/// (`None`: the empty tree), below the directory `base`, which ends in
/// `/` unless empty. `base` is restored before returning.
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
    let left_data = read_tree(objects, a)?;
    let left = items(objects, a, &left_data)?;
    let right_data = read_tree(objects, b)?;
    let right = items(objects, b, &right_data)?;
    let len = base.len();
    let check = |x: Option<&Item>, y: Option<&Item>, base: &mut Vec<u8>| {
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
            return Ok(file.is_some() && pathspec.matches(base));
        }
        if let (Some(xt), Some(yt)) = (x_tree, y_tree) {
            base.push(b'/');
            return trees_differ(objects, pathspec, Some(&xt.id), Some(&yt.id), base);
        }
        for side in [x, y].into_iter().flatten() {
            if side.is_tree() {
                base.truncate(len + name.len());
                base.push(b'/');
                if tree_has_match(objects, pathspec, &side.id, base)? {
                    return Ok(true);
                }
            } else {
                base.truncate(len + name.len());
                if pathspec.matches(base) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    };
    // Usually both trees have the same names in the same places: then
    // every entry pairs with the one at its position, no lookups needed.
    if left.len() == right.len()
        && left.iter().zip(&right).all(|(l, r)| l.name == r.name)
        && distinct_names(&left)
    {
        for (l, r) in left.iter().zip(&right) {
            if check(Some(l), Some(r), base)? {
                base.truncate(len);
                return Ok(true);
            }
        }
        base.truncate(len);
        return Ok(false);
    }
    let mut by_name: HashMap<&[u8], &Item> = HashMap::new();
    for r in &right {
        by_name.insert(r.name, r);
    }
    let mut seen: HashMap<&[u8], ()> = HashMap::new();
    for l in &left {
        seen.insert(l.name, ());
        if check(Some(l), by_name.get(l.name).copied(), base)? {
            base.truncate(len);
            return Ok(true);
        }
    }
    for r in &right {
        if !seen.contains_key(r.name) && check(None, Some(r), base)? {
            base.truncate(len);
            return Ok(true);
        }
    }
    base.truncate(len);
    Ok(false)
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
    let len = base.len();
    let data = read_tree(objects, Some(tree))?;
    for item in items(objects, Some(tree), &data)? {
        base.truncate(len);
        base.extend_from_slice(item.name);
        let hit = if item.is_tree() {
            match pathspec.dir_interest(base) {
                DirInterest::None => false,
                DirInterest::All => true,
                DirInterest::Maybe => {
                    base.push(b'/');
                    tree_has_match(objects, pathspec, &item.id, base)?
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
