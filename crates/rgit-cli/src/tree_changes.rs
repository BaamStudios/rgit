// SPDX-License-Identifier: MIT
//! Changes between two flat path lists (a tree, the index): the pairs
//! `commit` reports in its summary and in the "Changes to be committed"
//! section, with rename detection (`diff.renames`, default on).

use std::collections::BTreeMap;

use rgit_hash::ObjectId;
use rgit_object::Object;

use crate::Die;
use crate::repository::Repo;

/// Mode and object of one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Side {
    pub mode: u32,
    pub oid: ObjectId,
}

/// Path → side, sorted by path.
pub type Flat = BTreeMap<Vec<u8>, Side>;

/// One changed path. A rename has `old_path`.
#[derive(Debug, Clone)]
pub struct Pair {
    pub path: Vec<u8>,
    pub old_path: Option<Vec<u8>>,
    pub old: Option<Side>,
    pub new: Option<Side>,
    /// Similarity of a rename (`rgit_diff::diffcore::MAX_SCORE` units).
    pub score: u32,
}

impl Pair {
    pub fn is_rename(&self) -> bool {
        self.old_path.is_some()
    }

    pub fn type_changed(&self) -> bool {
        matches!((self.old, self.new), (Some(o), Some(n)) if o.mode & 0o170000 != n.mode & 0o170000)
    }
}

/// The blobs of `tree` (recursively) into `out`.
pub fn flatten_tree(repo: &Repo, tree: &ObjectId, out: &mut Flat) -> Result<(), Die> {
    flatten_tree_with(repo, tree, &|_| false, out)
}

/// [`flatten_tree`] keeping the directories `index` holds as sparse
/// directory entries whole: `dir/` with mode `040000` and the tree, as
/// [`crate::wt_status::index_flat`] lists such an entry.
pub fn flatten_tree_sparse(
    repo: &Repo,
    tree: &ObjectId,
    index: &rgit_index::Index,
    out: &mut Flat,
) -> Result<(), Die> {
    let sparse = |dir: &[u8]| {
        index
            .get(dir, rgit_index::Stage::MERGED)
            .is_some_and(|e| e.mode.is_dir())
    };
    flatten_tree_with(repo, tree, &sparse, out)
}

fn flatten_tree_with(
    repo: &Repo,
    tree: &ObjectId,
    whole: &dyn Fn(&[u8]) -> bool,
    out: &mut Flat,
) -> Result<(), Die> {
    fn walk(
        repo: &Repo,
        tree: &ObjectId,
        base: &[u8],
        whole: &dyn Fn(&[u8]) -> bool,
        out: &mut Flat,
    ) -> Result<(), Die> {
        let Some(Object::Tree(t)) = repo.read_object(tree) else {
            return Err(Die::Fatal(crate::messages::ls_tree::could_not_read(
                &tree.to_hex(),
            )));
        };
        for e in t.entries {
            let mut path = base.to_vec();
            path.extend_from_slice(&e.name);
            let mode = e.mode.canonical();
            if mode.is_tree() {
                path.push(b'/');
                if whole(&path) {
                    out.insert(
                        path,
                        Side {
                            mode: 0o040000,
                            oid: e.oid,
                        },
                    );
                } else {
                    walk(repo, &e.oid, &path, whole, out)?;
                }
            } else {
                out.insert(
                    path,
                    Side {
                        mode: mode.bits(),
                        oid: e.oid,
                    },
                );
            }
        }
        Ok(())
    }
    walk(repo, tree, b"", whole, out)
}

/// The blobs of the trees `old` and `new` where they differ: entries in
/// subtrees both trees share are left out of both lists. [`diff`] of the
/// two lists gives the same pairs as of the full lists, without reading
/// the unchanged parts of the trees.
pub fn changed_flats(repo: &Repo, old: &ObjectId, new: &ObjectId) -> Result<(Flat, Flat), Die> {
    /// Two trees and what changed between them.
    type Pair = (ObjectId, ObjectId, (Flat, Flat));
    thread_local! {
        /// The last pair of trees compared and what changed between them
        /// (a pick compares the same two trees to move the work tree and
        /// to print the summary).
        static LAST: std::cell::RefCell<Option<Pair>> =
            const { std::cell::RefCell::new(None) };
    }
    let hit = LAST.with(|l| {
        l.borrow()
            .as_ref()
            .filter(|(o, n, _)| o == old && n == new)
            .map(|(_, _, flats)| flats.clone())
    });
    if let Some(flats) = hit {
        return Ok(flats);
    }
    let flats = changed_flats_uncached(repo, old, new)?;
    LAST.with(|l| *l.borrow_mut() = Some((*old, *new, flats.clone())));
    Ok(flats)
}

fn changed_flats_uncached(
    repo: &Repo,
    old: &ObjectId,
    new: &ObjectId,
) -> Result<(Flat, Flat), Die> {
    fn entries(repo: &Repo, tree: Option<&ObjectId>) -> Result<Vec<rgit_object::TreeEntry>, Die> {
        let Some(tree) = tree else {
            return Ok(Vec::new());
        };
        match repo.read_object(tree) {
            Some(Object::Tree(t)) => Ok(t.entries),
            _ => Err(Die::Fatal(crate::messages::ls_tree::could_not_read(
                &tree.to_hex(),
            ))),
        }
    }
    fn walk(
        repo: &Repo,
        old: Option<&ObjectId>,
        new: Option<&ObjectId>,
        base: &[u8],
        out: (&mut Flat, &mut Flat),
    ) -> Result<(), Die> {
        let (old_out, new_out) = out;
        let a = entries(repo, old)?;
        let b = entries(repo, new)?;
        // Each name with its (mode, id) in the old and the new tree.
        type Sides = [Option<(u32, ObjectId)>; 2];
        let mut names: BTreeMap<&[u8], Sides> = BTreeMap::new();
        for e in &a {
            names.entry(&e.name).or_default()[0] = Some((e.mode.canonical().bits(), e.oid));
        }
        for e in &b {
            names.entry(&e.name).or_default()[1] = Some((e.mode.canonical().bits(), e.oid));
        }
        let is_tree = |m: u32| m & 0o170000 == 0o040000;
        for (name, [x, y]) in names {
            if x == y {
                continue;
            }
            let mut path = base.to_vec();
            path.extend_from_slice(name);
            let dir =
                |s: &Option<(u32, ObjectId)>| s.filter(|(m, _)| is_tree(*m)).map(|(_, id)| id);
            let (dx, dy) = (dir(&x), dir(&y));
            if dx.is_some() || dy.is_some() {
                let mut sub = path.clone();
                sub.push(b'/');
                walk(
                    repo,
                    dx.as_ref(),
                    dy.as_ref(),
                    &sub,
                    (&mut *old_out, &mut *new_out),
                )?;
            }
            for (side, out) in [(x, &mut *old_out), (y, &mut *new_out)] {
                if let Some((mode, oid)) = side.filter(|(m, _)| !is_tree(*m)) {
                    out.insert(path.clone(), Side { mode, oid });
                }
            }
        }
        Ok(())
    }
    let (mut a, mut b) = (Flat::new(), Flat::new());
    walk(repo, Some(old), Some(new), b"", (&mut a, &mut b))?;
    Ok((a, b))
}

/// The changes from `old` to `new`, sorted by (new) path. With `renames`,
/// deleted and added paths are paired up by rename detection
/// (`rgit_diff::diffcore`, default similarity); a rename is reported at
/// the added path.
pub fn diff(repo: &Repo, old: &Flat, new: &Flat, renames: bool) -> Vec<Pair> {
    use rgit_diff::diffcore::{self, Detect, FilePair, Side as CoreSide};
    let side = |path: &[u8], s: &Side| CoreSide {
        path: path.to_vec(),
        mode: s.mode,
        oid: s.oid,
        extra: (),
    };
    let mut input: Vec<FilePair<()>> = Vec::new();
    let mut oi = old.iter().peekable();
    let mut ni = new.iter().peekable();
    loop {
        let (one, two) = match (oi.peek(), ni.peek()) {
            (None, None) => break,
            (Some((op, os)), Some((np, ns))) if op == np => {
                let same = os == ns;
                let r = (Some(side(op, os)), Some(side(np, ns)));
                oi.next();
                ni.next();
                if same {
                    continue;
                }
                r
            }
            (Some((op, os)), n) if n.is_none_or(|(np, _)| op < np) => {
                let r = (Some(side(op, os)), None);
                oi.next();
                r
            }
            (_, Some((np, ns))) => {
                let r = (None, Some(side(np, ns)));
                ni.next();
                r
            }
            (Some(_), None) => unreachable!(),
        };
        input.push(FilePair::new(one, two));
    }
    let opts = diffcore::Options {
        detect: if renames {
            Detect::Renames
        } else {
            Detect::Off
        },
        ..Default::default()
    };
    let contents = |s: &CoreSide<()>| match repo.read_object(&s.oid) {
        Some(Object::Blob(b)) => b.data,
        _ => Vec::new(),
    };
    let (out, _) = diffcore::run(input, &opts, &contents);
    out.into_iter()
        .map(|p| {
            let renamed = p.status == diffcore::Status::Renamed;
            let flat = |s: &Option<CoreSide<()>>| {
                s.as_ref().map(|s| Side {
                    mode: s.mode,
                    oid: s.oid,
                })
            };
            Pair {
                path: p
                    .two
                    .as_ref()
                    .or(p.one.as_ref())
                    .map(|s| s.path.clone())
                    .unwrap_or_default(),
                old_path: if renamed {
                    p.one.as_ref().map(|s| s.path.clone())
                } else {
                    None
                },
                old: flat(&p.one),
                new: flat(&p.two),
                score: if renamed { p.score } else { 0 },
            }
        })
        .collect()
}

/// `a => b` with the common leading directories and trailing path
/// components put outside braces: `dir/{a => b}`.
pub fn rename_text(a: &[u8], b: &[u8]) -> Vec<u8> {
    let (pfx, sfx) = rename_split(a, b);
    let mut out = Vec::new();
    if pfx == 0 && sfx == 0 {
        out.extend_from_slice(a);
        out.extend_from_slice(b" => ");
        out.extend_from_slice(b);
        return out;
    }
    let mid = |p: &[u8]| p[pfx.min(p.len() - sfx)..p.len() - sfx].to_vec();
    out.extend_from_slice(&a[..pfx]);
    out.push(b'{');
    out.extend_from_slice(&mid(a));
    out.extend_from_slice(b" => ");
    out.extend_from_slice(&mid(b));
    out.push(b'}');
    out.extend_from_slice(&a[a.len() - sfx..]);
    out
}

pub use rgit_porcelain::diff::format::rename_split;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_texts() {
        assert_eq!(rename_text(b"f", b"g"), b"f => g");
        assert_eq!(rename_text(b"d/a", b"d/b"), b"d/{a => b}");
        assert_eq!(rename_text(b"a/x/f", b"b/x/f"), b"{a => b}/x/f");
        assert_eq!(rename_text(b"d/a/f", b"d/b/f"), b"d/{a => b}/f");
        assert_eq!(rename_text(b"d/f", b"f"), b"d/f => f");
        assert_eq!(rename_text(b"d/e", b"d/f/e"), b"d/{ => f}/e");
        assert_eq!(rename_text(b"d/f/e", b"d/f/f/e"), b"d/f/{ => f}/e");
        assert_eq!(rename_text(b"c/d/e", b"d/e"), b"{c/d => d}/e");
    }
}
