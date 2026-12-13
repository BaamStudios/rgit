// SPDX-License-Identifier: MIT
//! Patch ids (Documentation/git-patch-id.adoc): a hash of a patch with
//! line numbers and (unless verbatim) whitespace ignored. `git patch-id`
//! reads patches from text; `cherry`, `rev-list --cherry-*` and `rebase`
//! compute the id of a commit's diff against its first parent.
//!
//! The reading of the text was determined from the behaviour of
//! `git patch-id` on crafted input:
//!
//! - A line `commit <id>`, `From <id>` or a bare `<id>` starts the patch of
//!   that commit. Lines before the first `diff ` line of a patch are
//!   ignored.
//! - In a file header, `index` lines only record the object names, a line
//!   that does not start with a letter ends the patch, and `--- ` starts
//!   counting lines like a one-line hunk (so that `+++ ` follows). Every
//!   other line is hashed.
//! - Hunk headers are not hashed; their line counts tell where a hunk ends.
//!   After a hunk only another hunk or a `diff ` line continues the patch.
//!   `\ No newline` lines are hashed only with `--verbatim`.
//! - A binary file is hashed by the two object names of its `index` line;
//!   the rest is skipped up to and including the next `diff ` line.
//! - The unstable id is one hash over the whole patch. The stable id is the
//!   sum of the hashes of the parts between a hunk and the next `diff `
//!   line (and after a binary file), bytes added with carry, first byte
//!   lowest; so the order of the files does not matter.

pub use rgit_porcelain::patch_id::{Mode, Parser, of_text};

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use rgit_diff::diffcore::Detect;
use rgit_hash::{Hasher, ObjectId};
use rgit_object::Object;
use rgit_pathspec::Pathspec;

use crate::diff::collect::{Pair, TreeDiff};
use crate::diff::options::{DiffOpts, Formats};
use crate::diff::output::Output;
use crate::repository::Repo;

/// Patch ids of commits: the stable id of the diff against the first
/// parent (the empty tree for a root commit), without rename detection
/// and with full object names. Merges have none.
pub struct CommitIds<'r> {
    repo: &'r Repo,
    pathspec: Pathspec,
    /// Commits whose first parent is not used (shallow boundary).
    shallow: HashSet<ObjectId>,
    full: RefCell<HashMap<ObjectId, Option<ObjectId>>>,
    keys: RefCell<HashMap<ObjectId, Option<Rc<[u8]>>>>,
}

impl<'r> CommitIds<'r> {
    pub fn new(repo: &'r Repo) -> CommitIds<'r> {
        let shallow = std::fs::read(repo.setup.common_dir.join("shallow"))
            .unwrap_or_default()
            .split(|&b| b == b'\n')
            .filter_map(|l| ObjectId::from_hex(repo.hash, l).ok())
            .collect();
        CommitIds {
            repo,
            pathspec: Pathspec::default(),
            shallow,
            full: RefCell::new(HashMap::new()),
            keys: RefCell::new(HashMap::new()),
        }
    }

    /// Limit the diffs to `pathspec` (`rev-list --cherry-pick -- <paths>`).
    pub fn with_pathspec(mut self, pathspec: Pathspec) -> Self {
        self.pathspec = pathspec;
        self
    }

    /// The changed paths of `id` against its first parent; `None` for a
    /// merge or an unreadable commit.
    fn pairs(&self, id: &ObjectId) -> Option<Vec<Pair>> {
        let Some(Object::Commit(c)) = self.repo.read_object(id) else {
            return None;
        };
        let parents = if self.shallow.contains(id) {
            Vec::new()
        } else {
            c.parents().ok()?
        };
        if parents.len() > 1 {
            return None;
        }
        let tree = c.tree().ok()?;
        let parent_tree = match parents.first() {
            Some(p) => match self.repo.read_object(p) {
                Some(Object::Commit(pc)) => Some(pc.tree().ok()?),
                _ => return None,
            },
            None => None,
        };
        let mut w = TreeDiff {
            repo: self.repo,
            pathspec: &self.pathspec,
            recursive: true,
            show_trees: false,
            max_depth: None,
            pairs: Vec::new(),
        };
        w.walk(parent_tree.as_ref(), Some(&tree), b"").ok()?;
        Some(w.pairs)
    }

    /// A key that equal patch ids imply: the changed paths, each with
    /// whether it was added, deleted or modified. Needs no file contents.
    pub fn header_key(&self, id: &ObjectId) -> Option<Rc<[u8]>> {
        if let Some(found) = self.keys.borrow().get(id) {
            return found.clone();
        }
        let found = self.compute_key(id);
        self.keys.borrow_mut().insert(*id, found.clone());
        found
    }

    fn compute_key(&self, id: &ObjectId) -> Option<Rc<[u8]>> {
        let pairs = self.pairs(id)?;
        let mut key = Vec::new();
        for p in &pairs {
            key.push(match (&p.old, &p.new) {
                (None, _) => b'A',
                (_, None) => b'D',
                _ => b'M',
            });
            key.extend_from_slice(&p.path);
            key.push(0);
        }
        Some(key.into())
    }

    /// In a partial clone, fetch the blobs the patch ids of `ids` read in
    /// one batch instead of one request per diff.
    fn prefetch(&self, ids: &[ObjectId]) {
        if !crate::promisor::lazy().enabled() {
            return;
        }
        let cached = self.full.borrow();
        let mut blobs = Vec::new();
        for id in ids.iter().filter(|id| !cached.contains_key(id)) {
            for p in self.pairs(id).unwrap_or_default() {
                let blob = |s: &Option<crate::diff::collect::Side>| {
                    s.as_ref()
                        .filter(|s| s.mode & 0o170000 != 0o160000 && !s.oid.is_null())
                        .map(|s| s.oid)
                };
                let (old, new) = (blob(&p.old), blob(&p.new));
                if old != new {
                    blobs.extend(old);
                    blobs.extend(new);
                }
            }
        }
        if !blobs.is_empty() {
            self.repo.odb().prefetch(&blobs);
        }
    }

    /// The patch id of commit `id`.
    pub fn patch_id(&self, id: &ObjectId) -> Option<ObjectId> {
        if let Some(found) = self.full.borrow().get(id) {
            return *found;
        }
        let found = self.compute(id);
        self.full.borrow_mut().insert(*id, found);
        found
    }

    fn compute(&self, id: &ObjectId) -> Option<ObjectId> {
        let pairs = self.pairs(id)?;
        let opts = DiffOpts {
            full_index: true,
            detect: Some(Detect::Off),
            ..DiffOpts::default()
        };
        let formats = Formats {
            patch: true,
            ..Formats::default()
        };
        let out = Output::new(Some(self.repo), self.repo.hash, &opts, formats, false).ok()?;
        let text = out.render(pairs).ok()?.0;
        if text.is_empty() {
            // No change at all still has an id (of nothing).
            return Hasher::new(self.repo.hash).finalize().ok();
        }
        of_text(&text, self.repo.hash)
    }

    /// The commits of `left` and `right` with an equal patch id on the
    /// other side. Full ids are computed only for commits whose
    /// [`header key`](Self::header_key) occurs on the other side.
    pub fn equivalent(&self, left: &[ObjectId], right: &[ObjectId]) -> HashSet<ObjectId> {
        let keys = |ids: &[ObjectId]| -> Vec<(ObjectId, Rc<[u8]>)> {
            ids.iter()
                .filter_map(|id| Some((*id, self.header_key(id)?)))
                .collect()
        };
        let lk = keys(left);
        let rk = keys(right);
        let lset: HashSet<&[u8]> = lk.iter().map(|(_, k)| &k[..]).collect();
        let rset: HashSet<&[u8]> = rk.iter().map(|(_, k)| &k[..]).collect();
        let wanted: Vec<ObjectId> = lk
            .iter()
            .filter(|(_, k)| rset.contains(&k[..]))
            .chain(rk.iter().filter(|(_, k)| lset.contains(&k[..])))
            .map(|(id, _)| *id)
            .collect();
        self.prefetch(&wanted);
        let full = |list: &[(ObjectId, Rc<[u8]>)], other: &HashSet<&[u8]>| {
            list.iter()
                .filter(|(_, k)| other.contains(&k[..]))
                .filter_map(|(id, _)| Some((*id, self.patch_id(id)?)))
                .collect::<Vec<_>>()
        };
        let lf = full(&lk, &rset);
        let rf = full(&rk, &lset);
        let lids: HashSet<ObjectId> = lf.iter().map(|(_, p)| *p).collect();
        let rids: HashSet<ObjectId> = rf.iter().map(|(_, p)| *p).collect();
        let mut out = HashSet::new();
        out.extend(
            lf.iter()
                .filter(|(_, p)| rids.contains(p))
                .map(|(id, _)| *id),
        );
        out.extend(
            rf.iter()
                .filter(|(_, p)| lids.contains(p))
                .map(|(id, _)| *id),
        );
        out
    }
}
