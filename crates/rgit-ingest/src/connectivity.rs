// SPDX-License-Identifier: MIT
//! The connectivity check of a push: everything reachable from the new
//! tips, except what the existing references already reach, is present.
//! It answers the question `rev-list --objects --stdin --not --all`
//! asks, without a child process.

use std::collections::HashSet;

use rgit_hash::{HashKind, ObjectId};
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_revwalk::walk::objects::{ItemKind, ObjectLister, TreeItem, TreeSource};
use rgit_revwalk::walk::{CommitInfo, CommitSource, TraverseFailure, Walk, WalkOptions};

/// Why the tips are not connected.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum Disconnected {
    /// An object reachable from a tip is not in the object database.
    #[error("missing object {0}")]
    Missing(ObjectId),
    /// An object that should be a commit or tree is damaged.
    #[error("bad object {0}")]
    Bad(ObjectId),
    /// The walk over the commits stopped: reading the parents of `commit`
    /// failed because `parent` is missing (`missing`) or is no commit.
    #[error("cannot read parent {parent} of commit {commit}")]
    Parents {
        /// The commit whose parents were being read.
        commit: ObjectId,
        /// The parent that could not be read.
        parent: ObjectId,
        /// The parent is not in the database (else it is no commit).
        missing: bool,
    },
}

/// Checks that everything reachable from `tips` is present in `odb`,
/// leaving out what is reachable from `known` (the tips of the existing
/// references: `--not --all`). `shallow` holds the commits whose parents
/// are not followed.
///
/// A tip or known value that is a tag is followed to what it points to; a
/// known value that is missing or is no commit is ignored.
///
/// # Errors
/// [`Disconnected`] with the first missing or damaged object.
pub fn check_connected(
    odb: &ObjectDatabase,
    tips: &[ObjectId],
    known: &[ObjectId],
    shallow: &HashSet<ObjectId>,
) -> Result<(), Disconnected> {
    let hash = odb.hash_kind();
    let source = Commits { odb, shallow };
    let mut walk = Walk::new(source, WalkOptions::default());
    let mut roots: Vec<(ObjectId, ItemKind)> = Vec::new();
    for tip in tips {
        match peel(odb, tip, true)? {
            Some((id, ObjectKind::Commit)) => walk.push(&id, false)?,
            Some((id, ObjectKind::Tree)) => roots.push((id, ItemKind::Tree)),
            Some((id, _)) => roots.push((id, ItemKind::Blob)),
            None => {}
        }
    }
    for k in known {
        if let Ok(Some((id, ObjectKind::Commit))) = peel(odb, k, false) {
            walk.push(&id, true)?;
        }
    }
    let commits = collect(&mut walk, odb)?;
    let edges = walk.edges();
    let mut lister = ObjectLister::new(Trees { odb, hash });
    for edge in &edges {
        if let Some(tree) = commit_tree(odb, hash, edge) {
            let _ = lister.exclude_tree(&tree);
        }
    }
    for k in known {
        if let Ok(Some((id, ObjectKind::Tree))) = peel(odb, k, false) {
            let _ = lister.exclude_tree(&id);
        }
    }
    for c in &commits {
        let Some(tree) = commit_tree(odb, hash, c) else {
            return Err(Disconnected::Bad(*c));
        };
        lister.list_commit_tree(&tree, &mut |_, _| {})?;
    }
    for (id, kind) in roots {
        match kind {
            ItemKind::Tree => lister.list_tree(&id, b"", &mut |_, _| {})?,
            _ => {
                if lister.take(&id) && !odb.contains(&id) {
                    return Err(Disconnected::Missing(id));
                }
            }
        }
    }
    Ok(())
}

/// The commits reachable from `tips` but not from `known`
/// (`rev-list <tips> --not <known>`), newest first. Tags are followed to
/// their commits; a value that is no commit is left out.
///
/// # Errors
/// [`Disconnected`] with a commit that is missing or damaged.
pub fn unreached(
    odb: &ObjectDatabase,
    tips: &[ObjectId],
    known: &[ObjectId],
    shallow: &HashSet<ObjectId>,
) -> Result<Vec<ObjectId>, Disconnected> {
    let mut walk = Walk::new(Commits { odb, shallow }, WalkOptions::default());
    for tip in tips {
        if let Some((id, ObjectKind::Commit)) = peel(odb, tip, true)? {
            walk.push(&id, false)?;
        }
    }
    for k in known {
        if let Ok(Some((id, ObjectKind::Commit))) = peel(odb, k, false) {
            walk.push(&id, true)?;
        }
    }
    collect(&mut walk, odb)
}

/// All commits of `walk`; a failure to read a parent says which one, as
/// `rev-list` does.
fn collect(
    walk: &mut Walk<Commits<'_>>,
    odb: &ObjectDatabase,
) -> Result<Vec<ObjectId>, Disconnected> {
    walk.collect_all()
        .map_err(|e| match walk.traverse_failure() {
            Some(TraverseFailure::Parents { commit, parent }) => Disconnected::Parents {
                commit,
                parent,
                missing: !odb.contains(&parent),
            },
            _ => e,
        })
}

/// Follows tags from `id`. `Ok(None)` for a value that is not there (only
/// when `strict` is false); with `strict` a missing object is an error.
fn peel(
    odb: &ObjectDatabase,
    id: &ObjectId,
    strict: bool,
) -> Result<Option<(ObjectId, ObjectKind)>, Disconnected> {
    let mut id = *id;
    for _ in 0..64 {
        let Some(raw) = odb.read(&id).ok().flatten() else {
            return if strict {
                Err(Disconnected::Missing(id))
            } else {
                Ok(None)
            };
        };
        if raw.kind != ObjectKind::Tag {
            return Ok(Some((id, raw.kind)));
        }
        let tag = rgit_object::Tag::parse(odb.hash_kind(), &raw.data)
            .map_err(|_| Disconnected::Bad(id))?;
        id = tag.object().map_err(|_| Disconnected::Bad(id))?;
    }
    Err(Disconnected::Bad(id))
}

fn commit_tree(odb: &ObjectDatabase, hash: HashKind, id: &ObjectId) -> Option<ObjectId> {
    let raw = odb.read(id).ok().flatten()?;
    if raw.kind != ObjectKind::Commit {
        return None;
    }
    rgit_object::Commit::parse(hash, &raw.data)
        .ok()?
        .tree()
        .ok()
}

struct Commits<'a> {
    odb: &'a ObjectDatabase,
    shallow: &'a HashSet<ObjectId>,
}

impl CommitSource for Commits<'_> {
    type Error = Disconnected;

    fn load(&mut self, id: &ObjectId) -> Result<CommitInfo, Disconnected> {
        let raw = self
            .odb
            .read(id)
            .ok()
            .flatten()
            .ok_or(Disconnected::Missing(*id))?;
        if raw.kind != ObjectKind::Commit {
            return Err(Disconnected::Bad(*id));
        }
        let commit = rgit_object::Commit::parse(self.odb.hash_kind(), &raw.data)
            .map_err(|_| Disconnected::Bad(*id))?;
        let parents = if self.shallow.contains(id) {
            Vec::new()
        } else {
            commit.parents().map_err(|_| Disconnected::Bad(*id))?
        };
        let time = commit
            .committer()
            .and_then(|c| c.time())
            .map_or(0, |t| t.seconds);
        Ok(CommitInfo { parents, time })
    }
}

struct Trees<'a> {
    odb: &'a ObjectDatabase,
    hash: HashKind,
}

impl TreeSource for Trees<'_> {
    type Error = Disconnected;

    fn tree(&mut self, id: &ObjectId) -> Result<Vec<TreeItem>, Disconnected> {
        let raw = self
            .odb
            .read(id)
            .ok()
            .flatten()
            .ok_or(Disconnected::Missing(*id))?;
        if raw.kind != ObjectKind::Tree {
            return Err(Disconnected::Bad(*id));
        }
        let mut out = Vec::new();
        for e in rgit_object::TreeIter::new(self.hash, &raw.data) {
            let e = e.map_err(|_| Disconnected::Bad(*id))?;
            let kind = match e.mode_bits & 0o170000 {
                0o040000 => ItemKind::Tree,
                0o160000 => ItemKind::Gitlink,
                _ => ItemKind::Blob,
            };
            out.push(TreeItem {
                kind,
                name: e.name.to_vec(),
                id: e.oid,
            });
        }
        Ok(out)
    }

    fn has_blob(&mut self, id: &ObjectId) -> bool {
        self.odb.contains(id)
    }

    fn peek_blob(&mut self, id: &ObjectId) -> Option<Option<u64>> {
        self.odb.contains(id).then_some(None)
    }

    fn blob(
        &mut self,
        id: &ObjectId,
        _path: &[u8],
        _listed: bool,
    ) -> Result<Option<Option<u64>>, Disconnected> {
        Err(Disconnected::Missing(*id))
    }
}
