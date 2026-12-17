// SPDX-License-Identifier: MIT
//! The objects of a commit range (`rev-list --objects A..B`) and the LFS
//! pointer blobs among them ([`Repository::rev_list_objects`],
//! [`Repository::lfs_pointers`]).

use std::collections::VecDeque;

use bstr::BString;
use rgit_hash::{ObjectId, OidSet};
use rgit_object::ObjectKind as RawKind;
use rgit_odb::ObjectDatabase;
use rgit_revwalk::walk::{CommitInfo, CommitSource, Walk, WalkOptions};

use crate::{Error, ObjectKind, Repository, Result, messages};

/// One object of a commit range.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListedObject {
    /// The object.
    pub id: ObjectId,
    /// Its type.
    pub kind: ObjectKind,
    /// The path where the walk first met it (`dir/file` for a tree or
    /// blob, empty for a commit, a root tree and a tag).
    pub path: BString,
}

/// An LFS pointer file in a commit range ([`Repository::lfs_pointers`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LfsPointer {
    /// The path where the walk first met the pointer blob.
    pub path: BString,
    /// The pointer blob.
    pub blob: ObjectId,
    /// The object id of the large file: the hex digits after `sha256:`.
    pub oid: String,
    /// The size of the large file in bytes.
    pub size: u64,
}

/// The largest blob that is looked at as an LFS pointer file.
const POINTER_MAX: u64 = 1024;

/// Parses the text of an LFS pointer file: the version line
/// `version https://git-lfs.github.com/spec/v1` first, then `key value`
/// lines in order, with `oid sha256:<64 hex digits>` and `size <n>`.
pub(crate) fn parse_lfs_pointer(data: &[u8]) -> Option<(String, u64)> {
    let text = std::str::from_utf8(data).ok()?;
    let mut lines = text.lines();
    if lines.next()? != "version https://git-lfs.github.com/spec/v1" {
        return None;
    }
    let (mut oid, mut size) = (None, None);
    for line in lines {
        let (key, value) = line.split_once(' ')?;
        match key {
            "oid" => {
                let hex = value.strip_prefix("sha256:")?;
                if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                    return None;
                }
                oid = Some(hex.to_owned());
            }
            "size" => size = Some(value.parse::<u64>().ok()?),
            _ => {}
        }
    }
    Some((oid?, size?))
}

struct Commits<'a> {
    repo: &'a Repository,
    odb: &'a ObjectDatabase,
}

impl CommitSource for Commits<'_> {
    type Error = Error;

    fn load(&mut self, id: &ObjectId) -> Result<CommitInfo> {
        let history = self.repo.repo.history();
        match history.graph_commit(self.odb, id) {
            Ok(Some(c)) => {
                return Ok(CommitInfo {
                    parents: c.parents,
                    time: c.time,
                });
            }
            Ok(None) => {}
            Err(e) => return Err(crate::log::lookup_error(e)),
        }
        let data = read_kind(self.odb, id, RawKind::Commit)?;
        let bad = |_| Error::corrupt_message(messages::bad_commit(id));
        let hash = self.odb.hash_kind();
        let commit = rgit_object::Commit::parse(hash, &data).map_err(bad)?;
        let parents = if history.shallow().contains(id) {
            Vec::new()
        } else if let Some(grafted) = history.grafted_parents(id) {
            grafted.to_vec()
        } else {
            commit.parents().map_err(bad)?
        };
        Ok(CommitInfo {
            parents,
            time: commit
                .committer()
                .and_then(|c| c.time())
                .map_or(0, |t| t.seconds),
        })
    }
}

/// An entry of a tree: its kind, name and id.
struct Entry {
    kind: ObjectKind,
    name: Vec<u8>,
    id: ObjectId,
}

/// The entries of tree `id` in tree order; gitlinks are left out (the
/// commits of submodules are not objects of this repository).
fn tree_entries(odb: &ObjectDatabase, id: &ObjectId) -> Result<Vec<Entry>> {
    let data = read_kind(odb, id, RawKind::Tree)?;
    let mut out = Vec::new();
    for e in rgit_object::TreeIter::new(odb.hash_kind(), &data) {
        let e = e.map_err(|_| Error::corrupt_message(messages::not_a(id, "tree")))?;
        let kind = match e.mode_bits & 0o170000 {
            0o040000 => ObjectKind::Tree,
            0o160000 => continue,
            _ => ObjectKind::Blob,
        };
        out.push(Entry {
            kind,
            name: e.name.to_vec(),
            id: e.oid,
        });
    }
    Ok(out)
}

fn read_kind(odb: &ObjectDatabase, id: &ObjectId, kind: RawKind) -> Result<Vec<u8>> {
    match odb.read(id) {
        Ok(Some(raw)) if raw.kind == kind => Ok(raw.data),
        Ok(Some(_)) => Err(Error::corrupt_message(messages::not_a(id, kind.as_str()))),
        Ok(None) => Err(Error::ObjectNotFound { id: *id }),
        Err(e) => Err(Error::corrupt(e)),
    }
}

/// Follows tags from `id` to the commit they name.
fn peel_commit(odb: &ObjectDatabase, id: &ObjectId) -> Result<ObjectId> {
    let mut id = *id;
    for _ in 0..64 {
        match odb.read(&id) {
            Ok(Some(raw)) if raw.kind == RawKind::Commit => return Ok(id),
            Ok(Some(raw)) if raw.kind == RawKind::Tag => {
                let bad = |_| Error::corrupt_message(messages::bad_tag(&id));
                let tag = rgit_object::Tag::parse(odb.hash_kind(), &raw.data).map_err(bad)?;
                id = tag.object().map_err(bad)?;
            }
            Ok(Some(_)) => return Err(Error::corrupt_message(messages::not_a(&id, "commit"))),
            Ok(None) => return Err(Error::ObjectNotFound { id }),
            Err(e) => return Err(Error::corrupt(e)),
        }
    }
    Err(Error::corrupt_message(messages::bad_tag(&id)))
}

/// The objects of a commit range, one by one ([`Repository::rev_list_objects`]).
///
/// The commits of the range are found when the iterator is made; the
/// trees and blobs are read as the iterator advances, so stopping early
/// stops the reading. An error ends the iteration.
pub struct RevListObjects<'r> {
    odb: &'r ObjectDatabase,
    /// Trees and blobs already listed or known to the excluded side.
    seen: OidSet,
    commits: std::vec::IntoIter<ObjectId>,
    ready: VecDeque<ListedObject>,
    failed: bool,
}

impl std::fmt::Debug for RevListObjects<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RevListObjects").finish_non_exhaustive()
    }
}

impl<'r> RevListObjects<'r> {
    pub(crate) fn new(
        repo: &'r Repository,
        odb: &'r ObjectDatabase,
        include: &[ObjectId],
        exclude: &[ObjectId],
    ) -> Result<RevListObjects<'r>> {
        let mut walk = Walk::new(Commits { repo, odb }, WalkOptions::default());
        for id in include {
            walk.push(&peel_commit(odb, id)?, false)?;
        }
        for id in exclude {
            // A boundary that is not there or not a commit excludes nothing.
            if let Ok(c) = peel_commit(odb, id) {
                walk.push(&c, true)?;
            }
        }
        let commits = walk.collect_all()?;
        let edges = walk.edges();
        let mut seen = OidSet::default();
        for edge in &edges {
            if let Ok(tree) = commit_tree(odb, edge) {
                // An excluded side that cannot be read excludes less.
                let _ = mark_tree(odb, &tree, &mut seen);
            }
        }
        Ok(RevListObjects {
            odb,
            seen,
            commits: commits.into_iter(),
            ready: VecDeque::new(),
            failed: false,
        })
    }

    /// Lists commit `id` and its new trees and blobs into `self.ready`.
    fn advance(&mut self, id: ObjectId) -> Result<()> {
        let tree = commit_tree(self.odb, &id)?;
        self.ready.push_back(ListedObject {
            id,
            kind: ObjectKind::Commit,
            path: BString::default(),
        });
        if !self.seen.insert(tree) {
            return Ok(());
        }
        self.ready.push_back(ListedObject {
            id: tree,
            kind: ObjectKind::Tree,
            path: BString::default(),
        });
        // Depth first in tree order, as `rev-list --objects` shows them.
        let mut stack = vec![(tree_entries(self.odb, &tree)?.into_iter(), Vec::new())];
        while let Some((entries, dir)) = stack.last_mut() {
            let Some(entry) = entries.next() else {
                stack.pop();
                continue;
            };
            if !self.seen.insert(entry.id) {
                continue;
            }
            let mut path = dir.clone();
            path.extend_from_slice(&entry.name);
            self.ready.push_back(ListedObject {
                id: entry.id,
                kind: entry.kind,
                path: path.clone().into(),
            });
            if entry.kind == ObjectKind::Tree {
                path.push(b'/');
                let entries = tree_entries(self.odb, &entry.id)?.into_iter();
                stack.push((entries, path));
            }
        }
        Ok(())
    }
}

/// Marks tree `id` and everything below it as known.
fn mark_tree(odb: &ObjectDatabase, id: &ObjectId, seen: &mut OidSet) -> Result<()> {
    let mut stack = vec![*id];
    while let Some(t) = stack.pop() {
        if !seen.insert(t) {
            continue;
        }
        for e in tree_entries(odb, &t)? {
            match e.kind {
                ObjectKind::Tree => stack.push(e.id),
                _ => {
                    seen.insert(e.id);
                }
            }
        }
    }
    Ok(())
}

fn commit_tree(odb: &ObjectDatabase, id: &ObjectId) -> Result<ObjectId> {
    let data = read_kind(odb, id, RawKind::Commit)?;
    let bad = |_| Error::corrupt_message(messages::bad_commit(id));
    rgit_object::Commit::parse(odb.hash_kind(), &data)
        .map_err(bad)?
        .tree()
        .map_err(bad)
}

impl Iterator for RevListObjects<'_> {
    type Item = Result<ListedObject>;

    fn next(&mut self) -> Option<Result<ListedObject>> {
        loop {
            if let Some(o) = self.ready.pop_front() {
                return Some(Ok(o));
            }
            if self.failed {
                return None;
            }
            let id = self.commits.next()?;
            if let Err(e) = self.advance(id) {
                self.failed = true;
                return Some(Err(e));
            }
        }
    }
}

/// The LFS pointer files of a commit range, one by one
/// ([`Repository::lfs_pointers`]).
#[derive(Debug)]
pub struct LfsPointers<'r> {
    odb: &'r ObjectDatabase,
    objects: RevListObjects<'r>,
}

impl Iterator for LfsPointers<'_> {
    type Item = Result<LfsPointer>;

    fn next(&mut self) -> Option<Result<LfsPointer>> {
        loop {
            let object = match self.objects.next()? {
                Ok(o) => o,
                Err(e) => return Some(Err(e)),
            };
            if object.kind != ObjectKind::Blob {
                continue;
            }
            match self.odb.header(&object.id) {
                Ok(Some(h)) if h.size <= POINTER_MAX && h.kind == RawKind::Blob => {}
                _ => continue,
            }
            let data = match read_kind(self.odb, &object.id, RawKind::Blob) {
                Ok(d) => d,
                Err(e) => return Some(Err(e)),
            };
            if let Some((oid, size)) = parse_lfs_pointer(&data) {
                return Some(Ok(LfsPointer {
                    path: object.path,
                    blob: object.id,
                    oid,
                    size,
                }));
            }
        }
    }
}

pub(crate) fn lfs_pointers<'r>(
    repo: &'r Repository,
    odb: &'r ObjectDatabase,
    include: &[ObjectId],
    exclude: &[ObjectId],
) -> Result<LfsPointers<'r>> {
    Ok(LfsPointers {
        odb,
        objects: RevListObjects::new(repo, odb, include, exclude)?,
    })
}

impl Repository {
    /// The objects reachable from `include` and not from `exclude`, as
    /// `git rev-list --objects <include> --not <exclude>` lists them: the
    /// commits of the range, then for each commit the trees and blobs that
    /// the excluded side and the commits before it do not have, each once,
    /// with the path where it was first met. `include` and `exclude` hold
    /// commits or tags that point at commits; an excluded id that is not
    /// in the repository is ignored (a new branch has no old value).
    ///
    /// The iterator reads trees as it goes.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let old = repo.rev_parse("origin/main")?;
    /// let new = repo.rev_parse("HEAD")?;
    /// for object in repo.rev_list_objects(&[new], &[old])? {
    ///     let object = object?;
    ///     println!("{} {:?} {}", object.id, object.kind, object.path);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] and [`Error::Corrupt`] for a missing or
    /// damaged object (from the iterator as it meets it).
    pub fn rev_list_objects(
        &self,
        include: &[ObjectId],
        exclude: &[ObjectId],
    ) -> Result<RevListObjects<'_>> {
        RevListObjects::new(self, &self.odb, include, exclude)
    }

    /// The LFS pointer files among the blobs of a commit range (the
    /// blobs of [`Repository::rev_list_objects`] that are at most 1 KiB
    /// and parse as a pointer: the line `version
    /// https://git-lfs.github.com/spec/v1`, `oid sha256:<hex>` and
    /// `size <n>`). A blob that is at several paths is reported once, at
    /// the first.
    ///
    /// # Errors
    /// As [`Repository::rev_list_objects`].
    pub fn lfs_pointers(
        &self,
        include: &[ObjectId],
        exclude: &[ObjectId],
    ) -> Result<LfsPointers<'_>> {
        lfs_pointers(self, &self.odb, include, exclude)
    }
}
