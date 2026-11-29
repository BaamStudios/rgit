// SPDX-License-Identifier: MIT

//! Grouping the objects of a pack by path (`pack-objects --path-walk`,
//! `pack.usePathWalk`, `Documentation/technical/api-path-walk.adoc`).
//!
//! The root trees of the commits to pack (and of their excluded parents,
//! whose objects a thin pack may use as bases) are walked path by path:
//! all trees found at one path are read together, and every tree and blob
//! is put into the group of the first path it is found at. Trees are
//! grouped apart from blobs of the same name (`dir/` and `dir`). The delta
//! search then looks for deltas within each group first, so that versions
//! of the same file meet even when the name hash would put other files
//! between them (see [`WriteOptions::path_groups`](super::WriteOptions)).

use std::collections::{BTreeMap, HashMap, HashSet};

use rgit_hash::{HashKind, ObjectId};
use rgit_object::{Commit, TreeIter};

use super::{ListedObject, ObjectSource, WriteError};
use crate::ObjectKind;

/// The path groups of the objects of a pack, from [`path_groups`].
#[derive(Debug, Clone, Default)]
pub struct PathGroups {
    /// The group of each tree and blob, numbered from 1 in walk order.
    pub groups: HashMap<ObjectId, u32>,
    /// The commits walked.
    pub commits: usize,
    /// The paths that got at least one object.
    pub paths: usize,
}

impl PathGroups {
    /// The group of `id`, if it has one.
    pub fn group(&self, id: &ObjectId) -> Option<u32> {
        self.groups.get(id).copied()
    }
}

/// Group the trees and blobs of `objects` and `bases` (thin pack bases)
/// by the path they are first found at. Trees and blobs that no commit of
/// `objects` reaches (named as tips, or behind tags) are walked from where
/// they are, their own path being the top.
pub fn path_groups<S: ObjectSource + ?Sized>(
    source: &S,
    hash: HashKind,
    objects: &[ListedObject],
    bases: &[ListedObject],
) -> Result<PathGroups, WriteError> {
    let wanted: HashSet<ObjectId> = objects
        .iter()
        .chain(bases)
        .filter(|o| matches!(o.kind, ObjectKind::Tree | ObjectKind::Blob))
        .map(|o| o.id)
        .collect();
    let listed_commits: HashSet<ObjectId> = objects
        .iter()
        .filter(|o| o.kind == ObjectKind::Commit)
        .map(|o| o.id)
        .collect();
    let mut walk = PathWalk {
        source,
        hash,
        wanted: &wanted,
        out: PathGroups::default(),
    };
    let mut roots = Vec::new();
    let mut edge = Vec::new();
    for o in objects.iter().filter(|o| o.kind == ObjectKind::Commit) {
        walk.out.commits += 1;
        let Some(c) = walk.commit(&o.id)? else {
            continue;
        };
        roots.push(c.0);
        if !source.is_shallow(&o.id) {
            edge.extend(c.1.into_iter().filter(|p| !listed_commits.contains(p)));
        }
    }
    // The trees of the excluded parents: their objects are thin bases.
    for p in edge {
        if let Ok(Some((tree, _))) = walk.commit(&p) {
            roots.push(tree);
        }
    }
    walk.walk(roots)?;
    // What no commit reaches: trees walked on their own, blobs together.
    let mut rest: Vec<ObjectId> = Vec::new();
    for o in objects.iter().chain(bases) {
        if !wanted.contains(&o.id) || walk.out.groups.contains_key(&o.id) {
            continue;
        }
        if o.kind == ObjectKind::Tree {
            walk.walk(vec![o.id])?;
        } else {
            rest.push(o.id);
        }
    }
    walk.add(rest);
    Ok(walk.out)
}

struct PathWalk<'a, S: ObjectSource + ?Sized> {
    source: &'a S,
    hash: HashKind,
    wanted: &'a HashSet<ObjectId>,
    out: PathGroups,
}

impl<S: ObjectSource + ?Sized> PathWalk<'_, S> {
    /// The tree and parents of a commit; `None` when it cannot be read.
    fn commit(&self, id: &ObjectId) -> Result<Option<(ObjectId, Vec<ObjectId>)>, WriteError> {
        let Ok(Some(o)) = self.source.read(id) else {
            return Ok(None);
        };
        if o.kind != ObjectKind::Commit {
            return Ok(None);
        }
        let c = Commit::parse(self.hash, &o.data).map_err(|_| WriteError::Corrupt {
            id: *id,
            kind: ObjectKind::Commit,
        })?;
        let tree = c.tree().map_err(|_| WriteError::Corrupt {
            id: *id,
            kind: ObjectKind::Commit,
        })?;
        Ok(Some((tree, c.parents().unwrap_or_default())))
    }

    /// Put the objects of `ids` not grouped yet into a new group. Returns
    /// those objects.
    fn add(&mut self, ids: Vec<ObjectId>) -> Vec<ObjectId> {
        let next = self.out.paths as u32 + 1;
        let mut added = Vec::new();
        for id in ids {
            if self.wanted.contains(&id) && !self.out.groups.contains_key(&id) {
                self.out.groups.insert(id, next);
                added.push(id);
            }
        }
        if !added.is_empty() {
            self.out.paths += 1;
        }
        added
    }

    /// Walk the trees `roots` (all at the top) path by path, depth first,
    /// paths in name order.
    fn walk(&mut self, roots: Vec<ObjectId>) -> Result<(), WriteError> {
        let mut stack: Vec<(Vec<u8>, Vec<ObjectId>)> = vec![(Vec::new(), roots)];
        while let Some((dir, trees)) = stack.pop() {
            let trees = self.add(trees);
            let mut subdirs: BTreeMap<Vec<u8>, Vec<ObjectId>> = BTreeMap::new();
            let mut files: BTreeMap<Vec<u8>, Vec<ObjectId>> = BTreeMap::new();
            for t in &trees {
                let data = match self.source.read(t) {
                    Ok(Some(o)) if o.kind == ObjectKind::Tree => o.data,
                    // Thin bases need not be complete; the pack's own
                    // trees were read by the enumeration already.
                    _ => continue,
                };
                for e in TreeIter::new(self.hash, &data) {
                    let e = e.map_err(|_| WriteError::Corrupt {
                        id: *t,
                        kind: ObjectKind::Tree,
                    })?;
                    let mut path = dir.clone();
                    path.extend_from_slice(e.name);
                    match e.mode_bits & 0o170000 {
                        0o160000 => {}
                        0o040000 => {
                            path.push(b'/');
                            subdirs.entry(path).or_default().push(e.oid);
                        }
                        _ => files.entry(path).or_default().push(e.oid),
                    }
                }
            }
            for (_, ids) in files {
                self.add(ids);
            }
            for (path, ids) in subdirs.into_iter().rev() {
                if ids.iter().any(|id| !self.out.groups.contains_key(id)) {
                    stack.push((path, ids));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Object;
    use crate::write::SourceError;

    struct Mem(HashMap<ObjectId, Object>);

    impl ObjectSource for Mem {
        fn read(&self, id: &ObjectId) -> Result<Option<Object>, SourceError> {
            Ok(self.0.get(id).cloned())
        }
    }

    fn put(m: &mut Mem, kind: ObjectKind, data: Vec<u8>) -> ObjectId {
        let id = rgit_hash::hash_object(HashKind::Sha1, kind.name(), &data).unwrap();
        m.0.insert(id, Object { kind, data });
        id
    }

    fn tree(entries: &[(&str, &str, ObjectId)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (mode, name, id) in entries {
            out.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            out.extend_from_slice(id.as_bytes());
        }
        out
    }

    #[test]
    fn groups_follow_paths() {
        let mut m = Mem(HashMap::new());
        let a1 = put(&mut m, ObjectKind::Blob, b"one\n".to_vec());
        let a2 = put(&mut m, ObjectKind::Blob, b"two\n".to_vec());
        let b2 = put(&mut m, ObjectKind::Blob, b"other\n".to_vec());
        let d1 = put(&mut m, ObjectKind::Tree, tree(&[("100644", "a", a1)]));
        let d2 = put(&mut m, ObjectKind::Tree, tree(&[("100644", "a", a2)]));
        let r1 = put(
            &mut m,
            ObjectKind::Tree,
            tree(&[("100644", "a", a1), ("40000", "d", d1)]),
        );
        let r2 = put(
            &mut m,
            ObjectKind::Tree,
            tree(&[("100644", "a", a2), ("100644", "b", b2), ("40000", "d", d2)]),
        );
        let commit = |m: &mut Mem, tree: ObjectId, parent: Option<ObjectId>| {
            let mut c = format!("tree {}\n", tree.to_hex());
            if let Some(p) = parent {
                c.push_str(&format!("parent {}\n", p.to_hex()));
            }
            c.push_str("author A <a@b> 0 +0000\ncommitter A <a@b> 0 +0000\n\nm\n");
            put(m, ObjectKind::Commit, c.into_bytes())
        };
        let c1 = commit(&mut m, r1, None);
        let c2 = commit(&mut m, r2, Some(c1));
        let l = |id, kind| ListedObject::new(id, kind);
        let objects = [
            l(c2, ObjectKind::Commit),
            l(c1, ObjectKind::Commit),
            l(r2, ObjectKind::Tree),
            l(r1, ObjectKind::Tree),
            l(a2, ObjectKind::Blob),
            l(b2, ObjectKind::Blob),
            l(d2, ObjectKind::Tree),
            l(d1, ObjectKind::Tree),
            l(a1, ObjectKind::Blob),
        ];
        let g = path_groups(&m, HashKind::Sha1, &objects, &[]).unwrap();
        assert_eq!(g.commits, 2);
        assert_eq!(g.group(&r1), g.group(&r2));
        assert_eq!(g.group(&d1), g.group(&d2));
        assert_ne!(g.group(&d1), g.group(&r1));
        // `a` holds both versions of `a`; `d/a` holds nothing new.
        assert_eq!(g.group(&a1), g.group(&a2));
        assert_ne!(g.group(&a1), g.group(&b2));
        assert_eq!(g.group(&c1), None);
        // The top, `a`, `b`, `d/`.
        assert_eq!(g.paths, 4);
    }
}
