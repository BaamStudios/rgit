// SPDX-License-Identifier: MIT
//! Reachability for `repack` and `prune`.
//!
//! The starting points ([`Roots`]) are what `git-prune(1)` and
//! `git-repack(1)` describe: every reference of every worktree (including
//! the per-worktree ones such as `refs/bisect/*`), the `HEAD` of every
//! worktree, every entry of every reflog, and the objects named by the
//! index of every worktree (entries, cache-tree trees, resolve-undo
//! blobs), and the original `HEAD` and autostash of a rebase in progress.
//! Root references such as `ORIG_HEAD` or `MERGE_HEAD` are not
//! starting points (checked against the reference git).
//!
//! [`Walk`] marks everything reachable from a set of starting points:
//! commits by committer date (newest first), then the trees and blobs of
//! each commit; gitlinks are not followed and commits listed in
//! `.git/shallow` have no parents. A broken reference, or an object
//! missing on the way from a reference, is fatal: deleting objects with
//! an incomplete picture of what is reachable would lose data. Reflog
//! and index entries whose objects are gone are skipped, as git does.

use std::collections::{BinaryHeap, HashSet};
use std::path::{Path, PathBuf};

use rgit_hash::{HashKind, ObjectId};
use rgit_index::{Index, ReadOptions};
use rgit_object::{Commit, ObjectKind, Tag, TreeIter};
use rgit_odb::ObjectDatabase;
use rgit_pack::write::{ListedObject, name_hash as name_hash_of};
use rgit_refs::files::FilesStore;
use rgit_refs::reflog::FilesReflog;
use rgit_refs::{IterItem, IterOptions, RefStore};

use super::messages as msg;
use crate::Error;

/// A work tree as the walk sees it.
#[derive(Debug, Clone)]
pub struct WorktreeDir {
    /// Its git directory, absolute.
    pub git_dir: PathBuf,
    /// A linked work tree (not the main one).
    pub linked: bool,
    /// Its index file.
    pub index: PathBuf,
}

/// Reads an index file for the walk; with an object database, a sparse
/// index is to be expanded as git does for the walk (which writes the
/// trees of its cache tree). `None`: no usable index.
pub type ReadIndex<'a> = &'a dyn Fn(&Path, HashKind, Option<&ObjectDatabase>) -> Option<Index>;

/// Where the starting points of the walks come from.
pub struct Sources<'a> {
    /// The common directory, absolute.
    pub common: PathBuf,
    /// The object format.
    pub kind: HashKind,
    /// The main work tree first, then the linked ones.
    pub worktrees: Vec<WorktreeDir>,
    /// How index files are read.
    pub read_index: ReadIndex<'a>,
    /// Stop at broken references (git's `GIT_REF_PARANOIA`, on by
    /// default) instead of skipping them.
    pub paranoia: bool,
}

impl Sources<'_> {
    /// The sources of the repository of `setup`: its work trees as
    /// [`crate::worktrees::list`] finds them (each with its own `index`),
    /// index files read as they are ([`read_index`]), references checked.
    pub fn of_repository(setup: &rgit_repo::Setup) -> Sources<'static> {
        let worktrees = crate::worktrees::list(setup, false)
            .into_iter()
            .map(|wt| WorktreeDir {
                index: wt.git_dir.join("index"),
                linked: wt.id.is_some(),
                git_dir: wt.git_dir,
            })
            .collect();
        Sources {
            common: setup.absolute_common_dir(),
            kind: setup.format.object_format,
            worktrees,
            read_index: &read_index,
            paranoia: true,
        }
    }
}

/// An index file as it is (a sparse index is not expanded).
pub fn read_index(path: &Path, kind: HashKind, _odb: Option<&ObjectDatabase>) -> Option<Index> {
    Index::read_file(path, kind, &ReadOptions::default()).ok()
}

/// A reference that cannot be used as a starting point.
#[derive(Debug)]
pub enum BadRef {
    /// The file does not hold a reference value.
    Unparsable(String),
    /// The object it names does not exist.
    Missing(String),
}

/// Where a walk starts.
#[derive(Debug, Default)]
pub struct Roots {
    /// Values of references and `HEAD`s, with their names.
    pub refs: Vec<(String, ObjectId)>,
    /// Reflog and index entries (skipped when their object is gone).
    pub weak: Vec<ObjectId>,
}

/// Collect the starting points of the repository.
pub fn roots(sources: &Sources<'_>, odb: &ObjectDatabase) -> Result<Roots, BadRef> {
    let mut refs = Vec::new();
    let mut weak = Vec::new();
    collect_refs(
        sources,
        &mut |name, id, _| refs.push((name, id)),
        &mut |wt| {
            reflog_objects(
                &wt.git_dir,
                &sources.common,
                sources.kind,
                wt.linked,
                &mut weak,
            );
            // A rebase in progress keeps its original HEAD and autostash.
            for dir in ["rebase-merge", "rebase-apply"] {
                for file in ["orig-head", "autostash"] {
                    if let Ok(text) = std::fs::read_to_string(wt.git_dir.join(dir).join(file)) {
                        if let Ok(id) = ObjectId::from_hex(sources.kind, text.trim().as_bytes()) {
                            weak.push(id);
                        }
                    }
                }
            }
            index_objects(sources, &wt.index, Some(odb), &mut weak);
        },
    )?;
    let mut out = Roots { refs, weak };
    if sources.paranoia {
        if let Some((name, _)) = out.refs.iter().find(|(_, id)| !odb.contains(id)) {
            return Err(BadRef::Missing(name.clone()));
        }
    } else {
        out.refs.retain(|(_, id)| odb.contains(id));
    }
    Ok(out)
}

/// The values of the references and `HEAD`s of every worktree (as in
/// [`roots`], without reflogs and index entries), each with what the
/// store knows about its peeled value. Whether the objects exist is not
/// checked.
pub fn ref_tips(sources: &Sources<'_>) -> Result<Vec<(ObjectId, rgit_refs::Peeled)>, BadRef> {
    let mut out = Vec::new();
    collect_refs(
        sources,
        &mut |_, id, peeled| out.push((id, peeled)),
        &mut |_| {},
    )?;
    Ok(out)
}

/// Calls `each_ref` for the `HEAD` and the references of every worktree
/// (each shared reference once), then `each_worktree` for the worktree.
fn collect_refs(
    sources: &Sources<'_>,
    each_ref: &mut dyn FnMut(String, ObjectId, rgit_refs::Peeled),
    each_worktree: &mut dyn FnMut(&WorktreeDir),
) -> Result<(), BadRef> {
    let kind = sources.kind;
    let common = &sources.common;
    let mut seen_refs: HashSet<String> = HashSet::new();
    let paranoia = sources.paranoia;
    for wt in &sources.worktrees {
        let store = FilesStore::new(common, kind).with_worktree(&wt.git_dir);
        let linked = wt.linked;
        // HEAD of the worktree.
        match store.read_raw("HEAD") {
            Ok(Some(_)) => {
                if let Ok(Some(id)) = store.resolve_oid("HEAD") {
                    each_ref("HEAD".to_string(), id, rgit_refs::Peeled::Unknown);
                }
            }
            Ok(None) => {}
            Err(_) => return Err(BadRef::Unparsable("HEAD".to_string())),
        }
        let items = store
            .iter(&IterOptions::default())
            .map_err(|_| BadRef::Unparsable("refs/".to_string()))?;
        for item in items {
            let name = item.name().to_string();
            let per_worktree = rgit_refs::name::is_per_worktree(&name);
            // Shared references are the same in every worktree.
            let key = if linked && per_worktree {
                format!("{}\0{name}", wt.git_dir.display())
            } else {
                name.clone()
            };
            if !seen_refs.insert(key) {
                continue;
            }
            match item {
                IterItem::Ref(r) => {
                    if let Some(id) = r.oid {
                        each_ref(name, id, r.peeled);
                    }
                }
                // A broken file or a name git would not create: stop,
                // unless GIT_REF_PARANOIA=0 says to skip such references.
                IterItem::Broken(_) | IterItem::BadName(_) if paranoia => {
                    return Err(BadRef::Unparsable(name));
                }
                IterItem::Broken(_) | IterItem::BadName(_) => {}
            }
        }
        each_worktree(wt);
    }
    Ok(())
}

/// The objects of every reflog entry of every worktree, without null
/// ids (`rev-list --reflog`, `pack-objects --reflog`).
pub fn all_reflog_objects(sources: &Sources<'_>) -> Vec<ObjectId> {
    let mut out = Vec::new();
    for wt in &sources.worktrees {
        reflog_objects(
            &wt.git_dir,
            &sources.common,
            sources.kind,
            wt.linked,
            &mut out,
        );
    }
    out
}

/// The reflogs (as git names them in messages) with an entry whose object
/// is missing, in the order they are walked: git warns that they
/// "reference pruned commits".
pub fn pruned_reflogs(sources: &Sources<'_>, odb: &ObjectDatabase) -> Vec<String> {
    let mut out = Vec::new();
    for wt in &sources.worktrees {
        let linked = wt.linked;
        let logs = FilesReflog::new(&wt.git_dir, &sources.common, sources.kind);
        let Ok(names) = logs.list() else { continue };
        for name in names {
            if linked && !rgit_refs::name::is_per_worktree(&name) {
                continue;
            }
            let Ok(Some(entries)) = logs.read(&name) else {
                continue;
            };
            let pruned = entries
                .iter()
                .flat_map(|e| [e.old, e.new])
                .any(|id| !id.is_null() && !odb.contains(&id));
            if pruned {
                out.push(name);
            }
        }
    }
    out
}

/// The objects named by the index of every worktree (`--indexed-objects`).
pub fn all_index_objects(sources: &Sources<'_>) -> Vec<ObjectId> {
    let mut out = Vec::new();
    for wt in &sources.worktrees {
        index_objects(sources, &wt.index, None, &mut out);
    }
    out
}

/// Reflogs: the shared ones once (from the main worktree), the
/// per-worktree ones of each worktree.
fn reflog_objects(
    git_dir: &Path,
    common: &Path,
    kind: HashKind,
    linked: bool,
    out: &mut Vec<ObjectId>,
) {
    let logs = FilesReflog::new(git_dir, common, kind);
    let Ok(names) = logs.list() else { return };
    for name in names {
        let per_worktree = rgit_refs::name::is_per_worktree(&name);
        if linked && !per_worktree {
            continue;
        }
        if let Ok(Some(entries)) = logs.read(&name) {
            for e in entries {
                for id in [e.old, e.new] {
                    if !id.is_null() {
                        out.push(id);
                    }
                }
            }
        }
    }
}

/// The objects an index file names. With `odb`, a sparse index is
/// expanded as git does for the walk ([`Sources::read_index`]).
fn index_objects(
    sources: &Sources<'_>,
    path: &Path,
    odb: Option<&ObjectDatabase>,
    out: &mut Vec<ObjectId>,
) {
    let Some(index) = (sources.read_index)(path, sources.kind, odb) else {
        return;
    };
    for e in index.entries() {
        if !e.mode.is_gitlink() {
            out.push(e.id);
        }
    }
    if let Some(tree) = index.cache_tree() {
        let mut stack = vec![&tree.root];
        while let Some(node) = stack.pop() {
            if let Some(id) = node.id() {
                out.push(*id);
            }
            stack.extend(node.children.iter());
        }
    }
    // The blobs of the resolve undo records (not gitlinks).
    for r in index.resolve_undo() {
        for (mode, id) in r.stages.iter().flatten() {
            if mode & 0o170000 != 0o160000 {
                out.push(*id);
            }
        }
    }
}

/// The commits listed in `<git-dir>/shallow`.
pub fn shallow_commits(common: &Path, kind: HashKind) -> HashSet<ObjectId> {
    read_shallow(&shallow_path(common), kind)
}

/// Path of the shallow file.
pub fn shallow_path(common: &Path) -> PathBuf {
    common.join("shallow")
}

/// Drop the commits that no longer exist from `.git/shallow`; remove the
/// file when none is left.
pub fn prune_shallow(odb: &ObjectDatabase, common: &Path, kind: HashKind) {
    let path = shallow_path(common);
    let Ok(data) = std::fs::read(&path) else {
        return;
    };
    let mut kept = Vec::new();
    let mut changed = false;
    for line in data.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        match ObjectId::from_hex(kind, line) {
            Ok(id) if !odb.contains(&id) => changed = true,
            _ => {
                kept.extend_from_slice(line);
                kept.push(b'\n');
            }
        }
    }
    if !changed {
        return;
    }
    if kept.is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        let _ = std::fs::write(&path, kept);
    }
}

fn read_shallow(path: &Path, kind: HashKind) -> HashSet<ObjectId> {
    let Ok(data) = std::fs::read(path) else {
        return HashSet::new();
    };
    data.split(|&b| b == b'\n')
        .filter_map(|l| ObjectId::from_hex(kind, l).ok())
        .collect()
}

/// A commit waiting in the walk, newest first.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Queued {
    time: i64,
    seq: std::cmp::Reverse<u64>,
    id: ObjectId,
    tree: ObjectId,
    parents: Vec<ObjectId>,
}

/// Marks reachable objects.
pub struct Walk<'a> {
    odb: &'a ObjectDatabase,
    hash: HashKind,
    shallow: HashSet<ObjectId>,
    /// Everything marked so far.
    pub seen: HashSet<ObjectId>,
    /// The marked objects in walk order: per call the commits newest
    /// first and the tags, then trees and blobs.
    pub listed: Vec<ListedObject>,
    seq: u64,
    /// A missing parent of a commit is fatal also in a lenient walk (only
    /// missing tips are skipped there), as for git's `repack`.
    pub strict_parents: bool,
}

impl<'a> Walk<'a> {
    pub fn new(odb: &'a ObjectDatabase, shallow: HashSet<ObjectId>) -> Walk<'a> {
        Walk {
            odb,
            hash: odb.hash_kind(),
            shallow,
            seen: HashSet::new(),
            listed: Vec::new(),
            seq: 0,
            strict_parents: false,
        }
    }

    fn read(&self, id: &ObjectId) -> Option<rgit_object::RawObject> {
        self.odb.read(id).ok().flatten()
    }

    fn list(&mut self, id: ObjectId, kind: ObjectKind, tag_target: Option<ObjectId>) {
        self.listed.push(ListedObject {
            id,
            kind,
            tag_target,
            // No path: the delta search orders these by type and size.
            name_hash: 0,
        });
    }

    /// List a tree or blob met under a name in a tree.
    fn list_named(&mut self, id: ObjectId, kind: ObjectKind, name_hash: u32) {
        self.listed.push(ListedObject {
            id,
            kind,
            tag_target: None,
            name_hash,
        });
    }

    fn queue_commit(&mut self, id: ObjectId, data: &[u8]) -> Result<Queued, Error> {
        let c = Commit::parse(self.hash, data)
            .map_err(|_| Error::fatal(msg::bad_object(&id.to_hex())))?;
        let tree = c
            .tree()
            .map_err(|_| Error::fatal(msg::bad_object(&id.to_hex())))?;
        let parents = if self.shallow.contains(&id) {
            Vec::new()
        } else {
            c.parents()
                .map_err(|_| Error::fatal(msg::bad_object(&id.to_hex())))?
        };
        let time = c
            .committer()
            .and_then(|s| s.time())
            .map_or(0, |t| t.seconds);
        self.seq += 1;
        Ok(Queued {
            time,
            seq: std::cmp::Reverse(self.seq),
            id,
            tree,
            parents,
        })
    }

    /// Mark everything reachable from `tips`. With `lenient`, missing
    /// objects are skipped; otherwise they are fatal.
    pub fn walk(&mut self, tips: &[ObjectId], lenient: bool) -> Result<(), Error> {
        let mut queue: BinaryHeap<Queued> = BinaryHeap::new();
        let mut trees: Vec<ObjectId> = Vec::new();
        for &tip in tips {
            let mut id = tip;
            loop {
                if !self.seen.insert(id) {
                    break;
                }
                // Blobs are listed without reading them (they may be
                // large).
                if let Ok(Some(h)) = self.odb.header(&id) {
                    if h.kind == ObjectKind::Blob {
                        self.list(id, ObjectKind::Blob, None);
                        break;
                    }
                }
                let Some(o) = self.read(&id) else {
                    self.seen.remove(&id);
                    if lenient {
                        break;
                    }
                    return Err(Error::fatal(msg::unable_to_read(&id.to_hex())));
                };
                match o.kind {
                    ObjectKind::Commit => {
                        let q = self.queue_commit(id, &o.data)?;
                        queue.push(q);
                        break;
                    }
                    ObjectKind::Tree => {
                        self.seen.remove(&id);
                        trees.push(id);
                        break;
                    }
                    ObjectKind::Blob => {
                        self.list(id, ObjectKind::Blob, None);
                        break;
                    }
                    ObjectKind::Tag => {
                        let target = Tag::parse(self.hash, &o.data)
                            .and_then(|t| t.object())
                            .map_err(|_| Error::fatal(msg::bad_object(&id.to_hex())))?;
                        self.list(id, ObjectKind::Tag, Some(target));
                        id = target;
                    }
                }
            }
        }
        let mut commit_trees = Vec::new();
        while let Some(q) = queue.pop() {
            self.list(q.id, ObjectKind::Commit, None);
            commit_trees.push(q.tree);
            for p in q.parents {
                if !self.seen.insert(p) {
                    continue;
                }
                let parsed = match self.read(&p) {
                    Some(o) if o.kind == ObjectKind::Commit => Some(self.queue_commit(p, &o.data)?),
                    _ => None,
                };
                match parsed {
                    Some(pq) => queue.push(pq),
                    None if lenient && !self.strict_parents => {
                        self.seen.remove(&p);
                    }
                    None => {
                        return Err(Error::fatal(msg::failed_to_traverse(&q.id.to_hex()))
                            .with_diagnostics(vec![crate::Diagnostic::error(
                                msg::could_not_read(&p.to_hex()),
                            )]));
                    }
                }
            }
        }
        for t in commit_trees.into_iter().chain(trees) {
            self.walk_tree(t, lenient)?;
        }
        Ok(())
    }

    /// Mark `root` and everything below it (pre-order).
    fn walk_tree(&mut self, root: ObjectId, lenient: bool) -> Result<(), Error> {
        // Entries are listed with the hash of their name, which orders the
        // delta search (`git repack` packs with names too).
        let mut stack = vec![(root, 0)];
        while let Some((id, name_hash)) = stack.pop() {
            if !self.seen.insert(id) {
                continue;
            }
            let data = match self.read(&id) {
                Some(o) if o.kind == ObjectKind::Tree => o.data,
                _ if lenient => {
                    self.seen.remove(&id);
                    continue;
                }
                _ => return Err(Error::fatal(msg::unable_to_read_tree(&id.to_hex()))),
            };
            self.list_named(id, ObjectKind::Tree, name_hash);
            let mut subtrees = Vec::new();
            for entry in TreeIter::new(self.hash, &data) {
                let Ok(e) = entry else {
                    if lenient {
                        break;
                    }
                    return Err(Error::fatal(msg::bad_object(&id.to_hex())));
                };
                match e.mode_bits & 0o170000 {
                    0o160000 => {}
                    0o040000 => subtrees.push((e.oid, name_hash_of(e.name))),
                    _ => {
                        if self.seen.insert(e.oid) {
                            self.list_named(e.oid, ObjectKind::Blob, name_hash_of(e.name));
                        }
                    }
                }
            }
            // Visit the subtrees in tree order.
            stack.extend(subtrees.into_iter().rev());
        }
        Ok(())
    }
}
