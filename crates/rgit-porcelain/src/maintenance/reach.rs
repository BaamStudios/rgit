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

use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use rgit_hash::{HashKind, ObjectId};
use rgit_index::{Index, ReadOptions};
use rgit_object::{Commit, ObjectKind, Tag, TreeIter};
use rgit_odb::ObjectDatabase;
use rgit_pack::bitmap::name_hash_v1_continue;
use rgit_pack::write::ListedObject;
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
    /// The paths the objects of the index are found under (the first
    /// path of each): they order the delta search.
    pub names: std::collections::HashMap<ObjectId, Vec<u8>>,
}

/// Collect the starting points of the repository.
pub fn roots(sources: &Sources<'_>, odb: &ObjectDatabase) -> Result<Roots, BadRef> {
    let mut refs = Vec::new();
    let mut weak = Vec::new();
    let mut names = std::collections::HashMap::new();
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
            index_objects(sources, &wt.index, Some(odb), &mut weak, Some(&mut names));
        },
    )?;
    let mut out = Roots { refs, weak, names };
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

/// Add what the tag reference `id` points to, and what that peels to.
fn add_tagged(
    out: &mut rgit_hash::OidSet,
    odb: &ObjectDatabase,
    id: ObjectId,
    peeled: rgit_refs::Peeled,
) {
    out.insert(id);
    let mut id = id;
    match peeled {
        rgit_refs::Peeled::NotTag => {}
        rgit_refs::Peeled::Tag(p) => {
            out.insert(p);
        }
        rgit_refs::Peeled::Unknown => {
            for _ in 0..64 {
                let Ok(Some(o)) = odb.read(&id) else { break };
                if o.kind != ObjectKind::Tag {
                    break;
                }
                match rgit_object::Tag::parse(odb.hash_kind(), &o.data).and_then(|t| t.object()) {
                    Ok(next) => id = next,
                    Err(_) => break,
                }
            }
            out.insert(id);
        }
    }
}

/// What the references under `refs/tags/` point to, and what that peels
/// to: git writes these objects ahead of the others.
pub fn tagged_objects(sources: &Sources<'_>, odb: &ObjectDatabase) -> rgit_hash::OidSet {
    let mut out = rgit_hash::OidSet::default();
    let _ = collect_refs(
        sources,
        &mut |name, id, peeled| {
            if name.starts_with("refs/tags/") {
                add_tagged(&mut out, odb, id, peeled);
            }
        },
        &mut |_| {},
    );
    out
}

/// [`tagged_objects`] for the repository the object directory of `odb`
/// belongs to (`<common dir>/objects`); `None` when its references cannot
/// be found there.
pub fn tagged_objects_of(odb: &ObjectDatabase) -> Option<rgit_hash::OidSet> {
    let common = odb.loose().objects_dir().parent()?;
    if !common.join("refs").is_dir() && !common.join("reftable").is_dir() {
        return None;
    }
    let store = FilesStore::new(common, odb.hash_kind());
    let mut out = rgit_hash::OidSet::default();
    for item in store.iter(&IterOptions::prefix("refs/tags/")).ok()? {
        if let IterItem::Ref(r) = item {
            if let Some(id) = r.oid {
                add_tagged(&mut out, odb, id, r.peeled);
            }
        }
    }
    Some(out)
}

/// `objects` in the order git writes a pack in (see
/// [`rgit_pack::write::pack_order_tagged`]), for the references of the
/// repository `odb` belongs to; without them, the annotated tags among
/// `objects` stand for the tag references.
pub fn git_pack_order(odb: &ObjectDatabase, objects: &[ListedObject]) -> Vec<ListedObject> {
    let targets = rgit_pack::write::tag_targets(odb, objects);
    match tagged_objects_of(odb) {
        Some(tagged) => rgit_pack::write::pack_order_tagged(objects, &targets, &tagged),
        None => rgit_pack::write::pack_order(objects, &targets),
    }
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
        index_objects(sources, &wt.index, None, &mut out, None);
    }
    out
}

/// [`all_index_objects`] with the path each object is found under (the
/// first one for an object met twice).
pub fn all_index_objects_named(
    sources: &Sources<'_>,
) -> (Vec<ObjectId>, std::collections::HashMap<ObjectId, Vec<u8>>) {
    let mut out = Vec::new();
    let mut names = std::collections::HashMap::new();
    for wt in &sources.worktrees {
        index_objects(sources, &wt.index, None, &mut out, Some(&mut names));
    }
    (out, names)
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
    mut names: Option<&mut std::collections::HashMap<ObjectId, Vec<u8>>>,
) {
    let Some(index) = (sources.read_index)(path, sources.kind, odb) else {
        return;
    };
    let mut name = |id: ObjectId, path: &[u8]| {
        if let Some(n) = names.as_deref_mut() {
            n.entry(id).or_insert_with(|| path.to_vec());
        }
    };
    for e in index.entries() {
        if !e.mode.is_gitlink() {
            out.push(e.id);
            name(e.id, e.path());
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
                name(*id, &r.path);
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
    /// Missing objects below it are skipped.
    lenient: bool,
}

/// Marks reachable objects.
pub struct Walk<'a> {
    odb: &'a ObjectDatabase,
    hash: HashKind,
    shallow: HashSet<ObjectId>,
    /// Everything marked so far.
    pub seen: rgit_hash::OidSet,
    /// The marked objects in walk order: per call the commits newest
    /// first and the tags, then trees and blobs (depth first, in tree
    /// order).
    pub listed: Vec<ListedObject>,
    /// Per object of `listed`, the name hash a `.bitmap` stores for it
    /// ([`rgit_pack::bitmap::name_hash_v1`] of its whole path), 0 when
    /// it was not found in the tree of a commit.
    pub bitmap_names: Vec<u32>,
    /// What the listed annotated tags point to (for
    /// [`rgit_pack::write::pack_order`]).
    pub tag_targets: rgit_hash::OidMap<ObjectId>,
    /// Trees and blobs marked outside the trees of commits (tips, trees
    /// that tags point to); a bitmap names them by the path they are
    /// found under first in the trees of the commits.
    foreign: rgit_hash::OidSet,
    /// Whether `bitmap_names` are those of a walk over the trees of the
    /// listed commits alone: not when such a walk met a foreign object.
    names_exact: bool,
    seq: u64,
    /// A missing parent of a commit is fatal also in a lenient walk (only
    /// missing tips are skipped there), as for git's `repack`.
    pub strict_parents: bool,
    /// Objects read, to let go of the pages of the packs now and then.
    reads: std::cell::Cell<u32>,
    /// Tips listed without a path (position in `listed`): the first path
    /// a commit's tree has them under names them.
    unnamed: std::collections::HashMap<ObjectId, usize>,
    /// The paths index blobs are found under, for the order of
    /// the delta search.
    tip_names: std::collections::HashMap<ObjectId, Vec<u8>>,
}

impl<'a> Walk<'a> {
    pub fn new(odb: &'a ObjectDatabase, shallow: HashSet<ObjectId>) -> Walk<'a> {
        Walk {
            odb,
            hash: odb.hash_kind(),
            shallow,
            seen: HashSet::default(),
            listed: Vec::new(),
            bitmap_names: Vec::new(),
            tag_targets: rgit_hash::OidMap::default(),
            foreign: rgit_hash::OidSet::default(),
            names_exact: true,
            seq: 0,
            strict_parents: false,
            reads: std::cell::Cell::new(0),
            unnamed: Default::default(),
            tip_names: Default::default(),
        }
    }

    /// The paths objects named as tips are found under (index entries).
    pub fn set_tip_names(&mut self, names: std::collections::HashMap<ObjectId, Vec<u8>>) {
        self.tip_names = names;
    }

    /// Let go of the pages of the packs read through so far: the walk
    /// reads every object once, keeping them would make the whole of the
    /// packs resident.
    fn release_pages(&self) {
        if let Some(packs) = self.odb.packs() {
            for p in packs.set().packs_shared_list().iter() {
                p.release_pages();
            }
        }
    }

    fn read(&self, id: &ObjectId) -> Option<rgit_object::RawObject> {
        let reads = self.reads.get().wrapping_add(1);
        self.reads.set(reads);
        if reads % (1 << 16) == 0 {
            self.release_pages();
        }
        // Packs first, as git reads: in a packed repository asking the
        // loose store first costs a failed `open` per object.
        if !self.odb.has_replacements() {
            if let Some(packs) = self.odb.packs() {
                if let Ok(Some(o)) = rgit_odb::ObjectStore::read(packs.as_ref(), id) {
                    return Some(o);
                }
            }
        }
        self.odb.read(id).ok().flatten()
    }

    fn list(&mut self, id: ObjectId, kind: ObjectKind, tag_target: Option<ObjectId>) {
        if kind == ObjectKind::Blob {
            self.foreign.insert(id);
        }
        if let Some(target) = tag_target {
            self.tag_targets.insert(id, target);
        }
        // No path: the delta search orders these by type and size.
        if kind == ObjectKind::Blob {
            self.unnamed.insert(id, self.listed.len());
        }
        self.listed.push(ListedObject::new(id, kind));
        self.bitmap_names.push(0);
    }

    /// List a tree or blob met under a name in a tree; `full` is the
    /// bitmap name hash of its path.
    fn list_named(&mut self, id: ObjectId, kind: ObjectKind, name_hash: u32, full: u32) {
        self.listed.push(ListedObject {
            id,
            kind,
            name_hash,
            no_delta: false,
            phase: Default::default(),
        });
        self.bitmap_names.push(full);
    }

    /// The bitmap name hashes of the listed objects (see
    /// [`Walk::bitmap_names`]), or `None` when they may differ from those
    /// of a walk over the trees of the listed commits.
    pub fn exact_bitmap_names(&self) -> Option<&[u32]> {
        self.names_exact.then_some(&self.bitmap_names[..])
    }

    /// Mark the bitmap names as inexact (when objects were marked before
    /// the walk).
    pub fn names_inexact(&mut self) {
        self.names_exact = false;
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
            lenient: false,
        })
    }

    /// Mark everything reachable from `tips`. With `lenient`, missing
    /// objects are skipped; otherwise they are fatal.
    pub fn walk(&mut self, tips: &[ObjectId], lenient: bool) -> Result<(), Error> {
        let tips: Vec<(ObjectId, bool)> = tips.iter().map(|&t| (t, lenient)).collect();
        self.walk_tips(&tips)
    }

    /// Mark everything reachable from `strict` tips (missing objects are
    /// fatal) and `weak` ones (they are skipped), in one walk: all the
    /// commits newest first, as git walks all its tips at once.
    pub fn walk_strict_and_weak(
        &mut self,
        strict: &[ObjectId],
        weak: &[ObjectId],
    ) -> Result<(), Error> {
        let tips: Vec<(ObjectId, bool)> = strict
            .iter()
            .map(|&t| (t, false))
            .chain(weak.iter().map(|&t| (t, true)))
            .collect();
        self.walk_tips(&tips)
    }

    fn walk_tips(&mut self, tips: &[(ObjectId, bool)]) -> Result<(), Error> {
        let mut queue: BinaryHeap<Queued> = BinaryHeap::new();
        // Tags, blobs and trees named as tips are listed after the commits,
        // in the order met.
        let mut named: Vec<(ObjectId, ObjectKind, Option<ObjectId>, bool)> = Vec::new();
        for &(tip, lenient) in tips {
            let mut id = tip;
            loop {
                if !self.seen.insert(id) {
                    break;
                }
                // Blobs are listed without reading them (they may be
                // large).
                if let Ok(Some(h)) = self.odb.header(&id) {
                    if h.kind == ObjectKind::Blob {
                        self.seen.remove(&id);
                        named.push((id, ObjectKind::Blob, None, lenient));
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
                        let mut q = self.queue_commit(id, &o.data)?;
                        q.lenient = lenient;
                        queue.push(q);
                        break;
                    }
                    ObjectKind::Tree => {
                        self.seen.remove(&id);
                        named.push((id, ObjectKind::Tree, None, lenient));
                        break;
                    }
                    ObjectKind::Blob => {
                        self.seen.remove(&id);
                        named.push((id, ObjectKind::Blob, None, lenient));
                        break;
                    }
                    ObjectKind::Tag => {
                        let target = Tag::parse(self.hash, &o.data)
                            .and_then(|t| t.object())
                            .map_err(|_| Error::fatal(msg::bad_object(&id.to_hex())))?;
                        named.push((id, ObjectKind::Tag, Some(target), lenient));
                        id = target;
                    }
                }
            }
        }
        let mut commit_trees = Vec::new();
        while let Some(q) = queue.pop() {
            self.list(q.id, ObjectKind::Commit, None);
            commit_trees.push((q.tree, q.lenient));
            let lenient = q.lenient;
            for p in q.parents {
                if !self.seen.insert(p) {
                    continue;
                }
                let parsed = match self.read(&p) {
                    Some(o) if o.kind == ObjectKind::Commit => {
                        let mut pq = self.queue_commit(p, &o.data)?;
                        pq.lenient = lenient;
                        Some(pq)
                    }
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
        // As git lists them: a tree named as a tip with what is in it.
        for (id, kind, target, lenient) in named {
            let name = self.tip_names.get(&id).cloned().unwrap_or_default();
            match kind {
                ObjectKind::Tree => self.walk_tree(id, b"", lenient, false)?,
                ObjectKind::Blob => {
                    // Met in a tree of an earlier tip: listed there.
                    if self.seen.insert(id) {
                        if name.is_empty() {
                            self.list(id, kind, target);
                        } else {
                            self.foreign.insert(id);
                            self.list_named(id, kind, name_hash_v1_continue(0, &name), 0);
                        }
                    }
                }
                _ => self.list(id, kind, target),
            }
        }
        for (t, lenient) in commit_trees {
            self.walk_tree(t, b"", lenient, true)?;
        }
        self.release_pages();
        Ok(())
    }

    /// Mark `root` and everything below it: depth first, entries in tree
    /// order (as `git rev-list --objects` lists them). `of_commit`: the
    /// root tree of a commit (else everything marked is foreign).
    fn walk_tree(
        &mut self,
        root: ObjectId,
        name: &[u8],
        lenient: bool,
        of_commit: bool,
    ) -> Result<(), Error> {
        if !self.seen.insert(root) {
            self.met_seen(&root, of_commit);
            return Ok(());
        }
        let Some(data) = self.read_tree(root, lenient)? else {
            return Ok(());
        };
        let root_hash = name_hash_v1_continue(0, name);
        if !of_commit && name.is_empty() {
            self.unnamed.insert(root, self.listed.len());
        }
        self.list_tree(
            root,
            root_hash,
            if of_commit { root_hash } else { 0 },
            of_commit,
        );
        // Entries are listed with the hash of their name, which orders the
        // delta search (`git repack` packs with names too), and with the
        // bitmap name hash of their path. Per tree: its id, content, how
        // far it is walked, and the bitmap name hash of its path
        // continued by `/` (0 for a root tree).
        let mut stack = vec![(
            root,
            data,
            0usize,
            if name.is_empty() {
                0
            } else {
                name_hash_v1_continue(root_hash, b"/")
            },
        )];
        while let Some((tree, data, pos, prefix)) = stack.last_mut() {
            let mut iter = TreeIter::new(self.hash, &data[*pos..]);
            let Some(entry) = iter.next() else {
                stack.pop();
                continue;
            };
            *pos = data.len() - iter.rest().len();
            let Ok(e) = entry else {
                if lenient {
                    stack.pop();
                    continue;
                }
                return Err(Error::fatal(msg::bad_object(&tree.to_hex())));
            };
            let is_tree = match e.mode_bits & 0o170000 {
                0o160000 => continue,
                0o040000 => true,
                _ => false,
            };
            let oid = e.oid;
            let name_hash = name_hash_v1_continue(*prefix, e.name);
            if !self.seen.insert(oid) {
                self.met_seen(&oid, of_commit);
                if let Some(i) = self.unnamed.remove(&oid) {
                    self.listed[i].name_hash = name_hash;
                }
                continue;
            }
            let full = if of_commit { name_hash } else { 0 };
            if !is_tree {
                if !of_commit {
                    self.foreign.insert(oid);
                }
                self.list_named(oid, ObjectKind::Blob, name_hash, full);
                continue;
            }
            let Some(sub) = self.read_tree(oid, lenient)? else {
                continue;
            };
            self.list_tree(oid, name_hash, full, of_commit);
            stack.push((oid, sub, 0, name_hash_v1_continue(name_hash, b"/")));
        }
        Ok(())
    }

    /// An object met again in a tree: a walk over the trees of the
    /// commits alone would name it here when it was foreign.
    fn met_seen(&mut self, id: &ObjectId, of_commit: bool) {
        if of_commit && !self.foreign.is_empty() && self.foreign.contains(id) {
            self.names_exact = false;
        }
    }

    fn list_tree(&mut self, id: ObjectId, name_hash: u32, full: u32, of_commit: bool) {
        if !of_commit {
            self.foreign.insert(id);
        }
        self.list_named(id, ObjectKind::Tree, name_hash, full);
    }

    /// The content of tree `id` (just marked; unmarked again when it is
    /// missing in a lenient walk, `None` then).
    fn read_tree(&mut self, id: ObjectId, lenient: bool) -> Result<Option<Vec<u8>>, Error> {
        match self.read(&id) {
            Some(o) if o.kind == ObjectKind::Tree => Ok(Some(o.data)),
            _ if lenient => {
                self.seen.remove(&id);
                Ok(None)
            }
            _ => Err(Error::fatal(msg::unable_to_read_tree(&id.to_hex()))),
        }
    }
}

/// Gives the trees and blobs the path they have in the listed commits, as
/// git does for the delta search: the commits newest first, each with its
/// tree walked in tree order, an object keeping the first path it was
/// found under. Only listed objects are walked.
/// (`pack-objects --stdin-packs`, and the repacks that read packs like it.)
pub fn name_by_walk(odb: &ObjectDatabase, listed: &mut [ListedObject]) {
    let hash = odb.hash_kind();
    let index: HashMap<ObjectId, usize> =
        listed.iter().enumerate().map(|(n, o)| (o.id, n)).collect();
    let mut commits: Vec<(i64, usize, ObjectId)> = Vec::new();
    for (n, o) in listed.iter().enumerate() {
        if o.kind != ObjectKind::Commit {
            continue;
        }
        let Ok(Some(obj)) = odb.read(&o.id) else {
            continue;
        };
        let Ok(c) = Commit::parse(hash, &obj.data) else {
            continue;
        };
        if let Ok(tree) = c.tree() {
            commits.push((
                c.committer()
                    .and_then(|s| s.time())
                    .map_or(0, |t| t.seconds),
                n,
                tree,
            ));
        }
    }
    commits.sort_by_key(|&(time, n, _)| (std::cmp::Reverse(time), n));
    let mut named = vec![false; listed.len()];
    for (_, _, tree) in commits {
        let Some(&at) = index.get(&tree) else {
            continue;
        };
        if std::mem::replace(&mut named[at], true) {
            continue;
        }
        let mut path = Vec::new();
        walk_named(odb, &index, listed, &mut named, tree, &mut path);
    }
}

fn walk_named(
    odb: &ObjectDatabase,
    index: &HashMap<ObjectId, usize>,
    listed: &mut [ListedObject],
    named: &mut [bool],
    tree: ObjectId,
    path: &mut Vec<u8>,
) {
    let Ok(Some(obj)) = odb.read(&tree) else {
        return;
    };
    let hash = odb.hash_kind();
    for entry in TreeIter::new(hash, &obj.data).flatten() {
        if entry.mode_bits & 0o170000 == 0o160000 {
            continue;
        }
        let Some(&at) = index.get(&entry.oid) else {
            continue;
        };
        if std::mem::replace(&mut named[at], true) {
            continue;
        }
        let keep = path.len();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(entry.name);
        listed[at].name_hash = rgit_pack::write::name_hash(path);
        if entry.mode_bits & 0o170000 == 0o040000 {
            walk_named(odb, index, listed, named, entry.oid, path);
        }
        path.truncate(keep);
    }
}
